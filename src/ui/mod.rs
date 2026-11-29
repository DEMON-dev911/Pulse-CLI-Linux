//! # Pulse — terminal presentation layer
//!
//! Everything the user sees funnels through this module: the pixel-block
//! `PULSE` wordmark, the highlighted input band, action-specific spinner,
//! terminal-formatted Markdown, coloured tool cards and turn footer.
//!
//! Colour is emitted as **24-bit truecolor ANSI** (`\x1b[38;2;r;g;bm`) and is
//! suppressed automatically when stdout is not a terminal or `NO_COLOR` is set,
//! so piping Pulse into a file or another program stays clean.

pub mod diff;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use crossterm::style::Color;
use crossterm::style::{Attribute, ResetColor, SetAttribute, SetForegroundColor};
use indicatif::{ProgressBar, ProgressStyle};
use unicode_width::UnicodeWidthChar;

use crate::config::{AppConfig, ProviderStatus};

/// Width used to right-pad tool card rules.
const CARD_WIDTH: usize = 62;
/// Column at which the banner's second column starts.
const LABEL_W: usize = 5;

/// Render a multi-line block through one locked, buffered stdout handle so the
/// entire block reaches the terminal in a single write instead of one syscall
/// per line. Streaming output deliberately bypasses this — token latency wins
/// there — but banners, cards and summary tables are pure bulk formatting.
pub fn render_block<F>(f: F)
where
    F: FnOnce(&mut dyn Write),
{
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    f(&mut out);
    let _ = out.flush();
}

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// A named terminal palette.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub name: &'static str,
    /// Primary accent (the `PULSE` wordmark, the assistant bullet, card rules).
    pub accent: (u8, u8, u8),
    /// Secondary / dim accent.
    pub dim: (u8, u8, u8),
    pub ok: (u8, u8, u8),
    pub warn: (u8, u8, u8),
    pub err: (u8, u8, u8),
}

/// The default palette name, referenced by [`AppConfig`].
pub const DEFAULT_THEME: &str = "Electric Cyan";

/// Built-in palettes available to `/theme`.
pub const THEMES: [Palette; 5] = [
    Palette {
        name: "Electric Cyan",
        accent: (0, 229, 255),
        dim: (77, 208, 225),
        ok: (0, 230, 118),
        warn: (255, 214, 0),
        err: (255, 23, 68),
    },
    Palette {
        name: "Matrix Emerald",
        accent: (0, 255, 112),
        dim: (105, 220, 145),
        ok: (0, 230, 118),
        warn: (255, 214, 0),
        err: (255, 23, 68),
    },
    Palette {
        name: "Cyber Violet",
        accent: (190, 120, 255),
        dim: (190, 160, 220),
        ok: (0, 230, 118),
        warn: (255, 214, 0),
        err: (255, 23, 68),
    },
    Palette {
        name: "Solar Amber",
        accent: (255, 179, 0),
        dim: (255, 213, 128),
        ok: (0, 230, 118),
        warn: (255, 171, 0),
        err: (255, 61, 0),
    },
    Palette {
        name: "Monochrome Minimal",
        accent: (220, 220, 220),
        dim: (150, 150, 150),
        ok: (200, 200, 200),
        warn: (230, 230, 230),
        err: (180, 180, 180),
    },
];

static THEME_INDEX: AtomicUsize = AtomicUsize::new(0);

/// The currently active palette.
pub fn palette() -> &'static Palette {
    let idx = THEME_INDEX.load(Ordering::Relaxed);
    &THEMES[idx.min(THEMES.len() - 1)]
}

/// Select a palette by (case-insensitive) name. Returns the new name on success.
pub fn set_theme(name: &str) -> Option<&'static str> {
    let needle = name.trim().to_ascii_lowercase();
    let alias = match needle.as_str() {
        "emerald" => Some("Matrix Emerald"),
        "neon amber" => Some("Solar Amber"),
        _ => None,
    };
    let needle = alias.unwrap_or(&needle).to_ascii_lowercase();
    for (i, theme) in THEMES.iter().enumerate() {
        if theme.name.to_ascii_lowercase() == needle {
            THEME_INDEX.store(i, Ordering::Relaxed);
            return Some(theme.name);
        }
    }
    None
}

/// Advance to the next palette, wrapping around.
pub fn cycle_theme() -> &'static str {
    let next = (THEME_INDEX.load(Ordering::Relaxed) + 1) % THEMES.len();
    THEME_INDEX.store(next, Ordering::Relaxed);
    THEMES[next].name
}

// ---------------------------------------------------------------------------
// Low-level colour primitives
// ---------------------------------------------------------------------------

const RESET: &str = "\x1b[0m";
const DIM_GREY: &str = "\x1b[90m";

fn colors_enabled() -> bool {
    #[cfg(test)]
    {
        return false;
    }
    #[allow(unreachable_code)]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
        })
    }
}

fn fg(rgb: (u8, u8, u8)) -> String {
    format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2)
}

/// Wrap `s` in a truecolor foreground escape (no-op when colour is disabled).
pub fn paint(s: &str, rgb: (u8, u8, u8)) -> String {
    if !colors_enabled() {
        return s.to_string();
    }
    format!("{}{}{}", fg(rgb), s, RESET)
}

/// Wrap `s` in a truecolor foreground escape plus bold.
pub fn paint_bold(s: &str, rgb: (u8, u8, u8)) -> String {
    if !colors_enabled() {
        return s.to_string();
    }
    format!("\x1b[1m{}{}{}", fg(rgb), s, RESET)
}

/// Dim grey metadata (`\x1b[90m`).
pub fn dim(s: &str) -> String {
    if !colors_enabled() {
        return s.to_string();
    }
    format!("{DIM_GREY}{s}{RESET}")
}

// ---------------------------------------------------------------------------
// Theme accessors
// ---------------------------------------------------------------------------

/// Primary accent (electric cyan by default).
pub fn accent(s: &str) -> String {
    paint(s, palette().accent)
}

/// Bold primary accent.
pub fn accent_bold(s: &str) -> String {
    paint_bold(s, palette().accent)
}

/// Secondary accent.
pub fn accent_dim(s: &str) -> String {
    paint(s, palette().dim)
}

/// Dimmed grey metadata.
pub fn muted(s: &str) -> String {
    dim(s)
}

/// Success colour.
pub fn ok(s: &str) -> String {
    paint(s, palette().ok)
}

/// Warning colour.
pub fn warn_text(s: &str) -> String {
    paint(s, palette().warn)
}

/// Error colour.
pub fn err_text(s: &str) -> String {
    paint(s, palette().err)
}

// ---------------------------------------------------------------------------
// Status lines
// ---------------------------------------------------------------------------

pub fn info(msg: &str) {
    println!("{} {}", accent_bold("▸"), msg);
}

pub fn print_personalized_greeting(name: &str, friendliness: &str) {
    let greeting = match friendliness {
        "casual-friendly" => format!("Welcome back, {name}! What are we working on?"),
        "strictly-professional" => format!("Welcome back, {name}. Ready when you are."),
        "witty-concise" => format!("Hey {name} — let's make it work."),
        _ => format!("Welcome back, {name}. What would you like to tackle?"),
    };
    println!("  {}", muted(&greeting));
}

pub fn success(msg: &str) {
    println!("{} {}", ok("✔"), msg);
}

pub fn warn(msg: &str) {
    println!("{} {}", paint_bold("⚠", palette().warn), warn_text(msg));
}

pub fn error(msg: &str) {
    eprintln!("{} {}", paint_bold("✖", palette().err), err_text(msg));
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

pub fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

pub fn human_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*c as char);
    }
    out
}

/// Shorten an absolute path relative to the project root when possible.
pub fn rel_path<'a>(root: &Path, path: &'a Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

// ---------------------------------------------------------------------------
// Project introspection
// ---------------------------------------------------------------------------

/// Detected project stacks, in priority order.
pub fn detect_stack(root: &Path) -> Vec<&'static str> {
    let mut stacks = Vec::new();
    if root.join("Cargo.toml").exists() {
        stacks.push("Rust");
    }
    if root.join("package.json").exists() {
        stacks.push("Node/TS");
    }
    if root.join("tsconfig.json").exists() && !stacks.contains(&"Node/TS") {
        stacks.push("Node/TS");
    }
    if root.join("pyproject.toml").exists()
        || root.join("requirements.txt").exists()
        || root.join("setup.py").exists()
    {
        stacks.push("Python");
    }
    if root.join("go.mod").exists() {
        stacks.push("Go");
    }
    if stacks.is_empty() {
        stacks.push("unknown");
    }
    stacks
}

/// Current git branch, read straight from `.git/HEAD` (no subprocess).
pub fn git_branch(root: &Path) -> Option<String> {
    let head = root.join(".git").join("HEAD");
    let content = std::fs::read_to_string(head).ok()?;
    let content = content.trim();
    if let Some(reference) = content.strip_prefix("ref:") {
        let reference = reference.trim();
        Some(
            reference
                .rsplit('/')
                .next()
                .unwrap_or(reference)
                .to_string(),
        )
    } else if !content.is_empty() {
        Some(format!("detached@{}", &content[..content.len().min(7)]))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Banner
// ---------------------------------------------------------------------------

/// Paint a probe detail string according to its health
/// (`online` → ok, `reachable` → warn, anything else → error).
fn status_badge(detail: &str) -> String {
    if detail.starts_with("online") {
        ok(detail)
    } else if detail.starts_with("reachable") {
        warn_text(detail)
    } else {
        err_text(detail)
    }
}

const BANNER_ART: [&str; 6] = [
    "██████╗ ██╗   ██╗██╗     ███████╗███████╗",
    "██╔══██╗██║   ██║██║     ██╔════╝██╔════╝",
    "██████╔╝██║   ██║██║     ███████╗█████╗",
    "██╔═══╝ ██║   ██║██║     ╚════██║██╔══╝",
    "██║     ╚██████╔╝███████╗███████║███████╗",
    "╚═╝      ╚═════╝ ╚══════╝╚══════╝╚══════╝",
];

const BANNER_MIN_TERMINAL_WIDTH: usize = 58;

fn banner_layout(terminal_width: Option<u16>) -> (usize, bool) {
    let width = terminal_width.map_or(80, usize::from);
    (width, width > 0 && width < BANNER_MIN_TERMINAL_WIDTH)
}

fn banner_rgb(column: usize, width: usize) -> Color {
    let stops = [
        (0.0, (0u8, 229u8, 255u8)),
        (0.35, (56, 189, 248)),
        (0.72, (0, 95, 135)),
        (1.0, (0, 135, 175)),
    ];
    let progress = column as f32 / width.saturating_sub(1).max(1) as f32;
    let ((start_pos, start), (end_pos, end)) = stops
        .windows(2)
        .find_map(|pair| {
            let ((start_pos, start), (end_pos, end)) = (pair[0], pair[1]);
            (progress <= end_pos).then_some(((start_pos, start), (end_pos, end)))
        })
        .unwrap_or((stops[2], stops[3]));
    let local = ((progress - start_pos) / (end_pos - start_pos)).clamp(0.0, 1.0);
    let interpolate = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * local).round() as u8;
    Color::Rgb {
        r: interpolate(start.0, end.0),
        g: interpolate(start.1, end.1),
        b: interpolate(start.2, end.2),
    }
}

fn dim_banner_rgb(color: Color) -> Color {
    match color {
        Color::Rgb { r, g, b } => Color::Rgb {
            r: (r as f32 * 0.38).round() as u8,
            g: (g as f32 * 0.38).round() as u8,
            b: (b as f32 * 0.38).round() as u8,
        },
        other => other,
    }
}

fn pixel_banner() -> Vec<Vec<char>> {
    let width = BANNER_ART
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or_default();
    let mut rows = BANNER_ART
        .iter()
        .map(|row| {
            let mut chars = row.chars().collect::<Vec<_>>();
            chars.resize(width, ' ');
            chars
        })
        .collect::<Vec<_>>();

    for y in (1..rows.len()).rev() {
        for x in (1..width).rev() {
            if rows[y][x] == ' ' && rows[y - 1][x - 1] != ' ' && (x + y) % 3 == 0 {
                rows[y][x] = if (x + y) % 2 == 0 { '▒' } else { '░' };
            }
        }
    }
    rows
}

fn banner_glitch_marks(
    row: usize,
    width: usize,
    art_start: usize,
    art_width: usize,
) -> Vec<(usize, char)> {
    let art_end = art_start + art_width;
    let left = |offset: usize| art_start.saturating_sub(offset);
    let right = |offset: usize| (art_end + offset).min(width.saturating_sub(1));
    let far_right = width.saturating_sub(2 + row % 3);
    let marks = match row {
        0 => vec![(1, '.'), (left(4), '·'), (right(3), '_'), (far_right, '.')],
        1 => vec![
            (width.saturating_sub(5), '░'),
            (left(7), '_'),
            (right(6), '.'),
            (far_right, '·'),
        ],
        2 => vec![(2, '·'), (left(3), '.'), (right(4), '░'), (far_right, '-')],
        3 => vec![
            (width.saturating_sub(8), '.'),
            (left(6), '-'),
            (right(2), '_'),
            (far_right, '▫'),
        ],
        4 => vec![(3, '_'), (left(2), '░'), (right(5), '.'), (far_right, '·')],
        _ => vec![(1, '.'), (left(5), '·'), (right(3), '-'), (far_right, '_')],
    };
    marks
        .into_iter()
        .filter(|(column, _)| *column < width && (*column < art_start || *column >= art_end))
        .collect()
}

fn banner_rgb_is_shadow(character: char) -> bool {
    matches!(character, '▒' | '░' | '.' | '▫' | '_' | '-')
}

fn write_banner_char(out: &mut dyn Write, character: char, color: Color, colored: bool) {
    if colored {
        if let Color::Rgb { r, g, b } = color {
            let _ = write!(out, "\x1b[38;2;{r};{g};{b}m{character}{RESET}");
            return;
        }
    }
    let _ = write!(out, "{character}");
}

fn write_banner_block(out: &mut dyn Write, character: char, color: Color, colored: bool) {
    if colored {
        if let Color::Rgb { r, g, b } = color {
            let _ = write!(out, "\x1b[1m\x1b[38;2;{r};{g};{b}m{character}{RESET}");
            return;
        }
    }
    let _ = write!(out, "{character}");
}

fn write_compact_banner(out: &mut dyn Write, terminal_width: usize, colored: bool) {
    let text = "> PULSE";
    let indent = if terminal_width >= text.chars().count() + 2 {
        2
    } else {
        0
    };
    let visible = terminal_width
        .saturating_sub(indent)
        .min(text.chars().count());
    let _ = write!(out, "{}", " ".repeat(indent));
    for (column, character) in text.chars().take(visible).enumerate() {
        write_banner_char(
            out,
            character,
            banner_rgb(column, text.chars().count()),
            colored,
        );
    }
    let _ = writeln!(out);
}

fn write_pixel_banner(out: &mut dyn Write, terminal_width: usize, colored: bool) {
    let artwork = pixel_banner();
    let artwork_width = artwork.first().map_or(0, Vec::len);
    let width = terminal_width.max(artwork_width);
    let indent = width.saturating_sub(artwork_width) / 2;
    for (row_index, row) in artwork.into_iter().enumerate() {
        let mut line = vec![' '; width];
        line[indent..indent + artwork_width].copy_from_slice(&row);
        for (column, character) in banner_glitch_marks(row_index, width, indent, artwork_width) {
            line[column] = character;
        }
        for (column, character) in line.into_iter().enumerate() {
            let color = banner_rgb(column, width);
            let color = if banner_rgb_is_shadow(character) {
                dim_banner_rgb(color)
            } else {
                color
            };
            if character != ' ' && !banner_rgb_is_shadow(character) {
                write_banner_block(out, character, color, colored);
            } else {
                write_banner_char(out, character, color, colored);
            }
        }
        let _ = writeln!(out);
    }
}

fn write_centered_tagline(out: &mut dyn Write, terminal_width: usize, colored: bool) {
    let left = "─── /// ───";
    let right = "─── \\\\\\ ───";
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let tagline = format!("Autonomous Terminal Coding Runtime  •  {version}");
    if tagline.chars().count() + 2 > terminal_width {
        return;
    }
    let full_width = left.chars().count() + right.chars().count() + tagline.chars().count() + 4;
    let show_sides = full_width <= terminal_width;
    let content_width = if show_sides {
        full_width
    } else {
        tagline.chars().count()
    };
    let _ = write!(
        out,
        "{}",
        " ".repeat(terminal_width.saturating_sub(content_width) / 2)
    );
    if show_sides {
        write_banner_accent(out, left, colored);
        let _ = write!(out, " ");
    }

    if colored {
        let _ = write!(out, "\x1b[90mAutonomous ");
        let _ = write!(out, "\x1b[38;2;0;229;255mTerminal Coding");
        let _ = write!(out, "\x1b[90m Runtime  •  {version}\x1b[0m");
    } else {
        let _ = write!(out, "{tagline}");
    }
    if show_sides {
        let _ = write!(out, " ");
        write_banner_accent(out, right, colored);
    }
    let _ = writeln!(out);
}

fn write_banner_accent(out: &mut dyn Write, text: &str, colored: bool) {
    for character in text.chars() {
        write_banner_char(
            out,
            character,
            Color::Rgb {
                r: 0,
                g: 229,
                b: 255,
            },
            colored,
        );
    }
}

fn write_banner_anchor(out: &mut dyn Write, terminal_width: usize, colored: bool) {
    let anchor = "─────── ✦ ───────";
    if terminal_width < anchor.chars().count() {
        return;
    }
    let _ = write!(
        out,
        "{}",
        " ".repeat(terminal_width.saturating_sub(anchor.chars().count()) / 2)
    );
    write_banner_accent(out, anchor, colored);
    let _ = writeln!(out);
}

/// Print the responsive pixel-block startup banner.
///
/// ```text
///   (six-row cyberpunk pixel-block wordmark on wide terminals)
///   ─── /// ───  Autonomous Terminal Coding Runtime  •  v2.0.0  ─── \\\ ───
///
///   active   gemini-2.5-flash online (200) · 84ms  [provider fallback active]
///   url      https://generativelanguage.googleapis.com/v1beta/openai
///   cwd      /Users/workspace/project
///   branch   main · stack Rust · theme Electric Cyan
/// ```
pub fn print_banner(cfg: &AppConfig, status: &ProviderStatus, project_context: bool) {
    let branch = git_branch(&cfg.project_root).unwrap_or_else(|| "no-git".to_string());
    let stacks = detect_stack(&cfg.project_root).join(", ");
    let label = |name: &str| accent(&format!("{name:<width$}", width = LABEL_W));

    // Display only the configured model identifier, never the provider label.
    let model = if status.provider == crate::config::LOCAL_GATEWAY_LABEL {
        status.model.clone()
    } else {
        format!("{} ({})", status.provider, status.model)
    };
    let latency = if status.latency_ms > 0 {
        dim(&format!(" · {}ms", status.latency_ms))
    } else {
        String::new()
    };
    let note = status
        .fallback_note
        .as_deref()
        .map(|n| format!(" {}", warn_text(&format!("[{n}]"))))
        .unwrap_or_default();

    let (terminal_width, compact) =
        banner_layout(crossterm::terminal::size().ok().map(|(width, _)| width));
    let colored = colors_enabled();

    render_block(|out| {
        let _ = writeln!(out);
        if compact {
            write_compact_banner(out, terminal_width, colored);
        } else {
            write_pixel_banner(out, terminal_width, colored);
        }
        let _ = writeln!(out);
        write_centered_tagline(out, terminal_width, colored);
        write_banner_anchor(out, terminal_width, colored);

        let _ = writeln!(
            out,
            "  {}  {} {}{latency}{note}",
            label("active"),
            accent_bold(&model),
            status_badge(&status.detail),
        );
        let _ = writeln!(out, "  {}  {}", label("url"), dim(&status.base_url));
        let _ = writeln!(
            out,
            "  {}  {}",
            label("cwd"),
            dim(&cfg.project_root.display().to_string())
        );
        let _ = writeln!(
            out,
            "  {}  {}",
            label("branch"),
            dim(&format!(
                "{branch} · stack {stacks} · theme {}",
                palette().name
            ))
        );
        if project_context {
            let _ = writeln!(out, "  {}", dim("project context · PULSE.md active"));
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}",
            dim("  type a request · /help for commands · Ctrl+C cancels · Ctrl+D exits")
        );
        let _ = writeln!(out);
    });
}

pub fn print_banner_with_style(
    cfg: &AppConfig,
    status: &ProviderStatus,
    project_context: bool,
    style: &str,
) {
    match style {
        "none" => {}
        "full" => print_banner(cfg, status, project_context),
        _ => {
            let model = if status.provider == crate::config::LOCAL_GATEWAY_LABEL {
                status.model.clone()
            } else {
                format!("{} ({})", status.provider, status.model)
            };
            let latency = if status.latency_ms > 0 {
                format!(" · {}ms", status.latency_ms)
            } else {
                String::new()
            };
            render_block(|out| {
                let (width, _) =
                    banner_layout(crossterm::terminal::size().ok().map(|(width, _)| width));
                write_compact_banner(out, width, colors_enabled());
                let _ = writeln!(
                    out,
                    "  active  {} {}{latency}",
                    accent_bold(&model),
                    status_badge(&status.detail),
                );
                let _ = writeln!(out, "  url     {}", dim(&status.base_url));
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Prompt, input band & guide ribbon
// ---------------------------------------------------------------------------

/// The line-editor prompt: a cyan `❯` glyph.
pub fn prompt_string(_cfg: &AppConfig) -> String {
    if colors_enabled() {
        format!(
            "{}{}{}❯{}{}{} \x1b[K",
            crossterm::style::SetBackgroundColor(Color::Rgb {
                r: 38,
                g: 38,
                b: 38
            }),
            SetForegroundColor(Color::Rgb {
                r: 0,
                g: 229,
                b: 255
            }),
            SetAttribute(Attribute::Bold),
            SetAttribute(Attribute::Reset),
            crossterm::style::SetBackgroundColor(Color::Rgb {
                r: 38,
                g: 38,
                b: 38
            }),
            SetForegroundColor(Color::White)
        )
    } else {
        "❯ ".to_string()
    }
}

/// Echo a submitted query inside a full-width reverse-video band.
pub fn print_input_band(query: &str) {
    let width = crossterm::terminal::size()
        .map(|(columns, _)| columns as usize)
        .unwrap_or_else(|_| query.chars().count() + 3);
    let visible = query.chars().count() + 3;
    let padding = width.saturating_sub(visible);
    if !colors_enabled() {
        println!("❯ {query}{}", " ".repeat(padding));
        return;
    }
    let background = Color::Rgb {
        r: 38,
        g: 38,
        b: 38,
    };
    let cyan = Color::Rgb {
        r: 0,
        g: 229,
        b: 255,
    };
    print!(
        "{}{}{}{}{}{}{}{}{}{}{}",
        SetForegroundColor(Color::White),
        crossterm::style::SetBackgroundColor(background),
        " ",
        SetForegroundColor(cyan),
        SetAttribute(Attribute::Bold),
        "❯",
        SetAttribute(Attribute::Reset),
        crossterm::style::SetBackgroundColor(background),
        SetForegroundColor(Color::White),
        format!(" {query}{}", " ".repeat(padding)),
        format!("{}{}", SetAttribute(Attribute::Reset), ResetColor)
    );
    println!();
}

/// The guide ribbon rendered under the input band.
pub fn print_ribbon(vibe: bool, messages: usize, weight_bytes: usize, execution_mode: &str) {
    let auto_mode = if vibe {
        "auto mode on"
    } else {
        "auto mode off"
    };
    println!(
        "{}",
        dim(&format!(
            "  >> {auto_mode} · execution {execution_mode} · Shift+Tab to cycle · Esc to interrupt"
        ))
    );
    print_context_gauge(weight_bytes, messages);
}

/// A dimmed hint line.
pub fn print_hint(msg: &str) {
    println!("{}", dim(&format!("  {msg}")));
}

// ---------------------------------------------------------------------------
// Assistant stream rendering
// ---------------------------------------------------------------------------

/// Renders streamed assistant prose with a leading cyan bullet and a two-space
/// indent on every continuation line.
pub struct StreamRenderer {
    started: bool,
    rendered: bool,
    line: String,
    suppress_code_blocks: bool,
    in_code_block: bool,
    pending_code_fence: Vec<String>,
}

impl Default for StreamRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamRenderer {
    pub fn new() -> Self {
        Self {
            started: false,
            rendered: false,
            line: String::new(),
            suppress_code_blocks: false,
            in_code_block: false,
            pending_code_fence: Vec::new(),
        }
    }

    /// Whether any output has been written yet.
    pub fn started(&self) -> bool {
        self.started
    }

    /// Configure whether raw markdown code blocks should be hidden from terminal output.
    pub fn suppress_code_blocks(&mut self, suppress: bool) {
        self.suppress_code_blocks = suppress;
        if suppress {
            self.pending_code_fence.clear();
        }
    }

    /// Append a streamed chunk.
    pub fn push(&mut self, chunk: &str) {
        if !chunk.is_empty() {
            self.started = true;
        }
        for ch in chunk.chars() {
            if ch == '\n' {
                self.process_line(true);
            } else if ch != '\r' {
                self.line.push(ch);
            }
        }
        let _ = std::io::stdout().flush();
    }

    fn process_line(&mut self, newline: bool) {
        let trimmed = self.line.trim();
        if trimmed.starts_with("```") {
            if self.in_code_block {
                self.in_code_block = false;
                if !self.suppress_code_blocks {
                    for buffered in std::mem::take(&mut self.pending_code_fence) {
                        self.output_raw_line(&buffered, true);
                    }
                    let line = std::mem::take(&mut self.line);
                    self.output_raw_line(&line, newline);
                } else {
                    self.pending_code_fence.clear();
                    self.line.clear();
                }
                return;
            } else {
                self.in_code_block = true;
                if self.suppress_code_blocks {
                    self.line.clear();
                    return;
                }
                self.pending_code_fence.push(std::mem::take(&mut self.line));
                return;
            }
        }

        if self.in_code_block {
            if self.suppress_code_blocks {
                self.line.clear();
                return;
            }
            self.pending_code_fence.push(std::mem::take(&mut self.line));
            return;
        }

        self.render_line(newline);
    }

    fn output_raw_line(&mut self, line: &str, newline: bool) {
        self.line = line.to_string();
        self.render_line(newline);
    }

    fn render_line(&mut self, newline: bool) {
        if !self.rendered {
            print!("\r\x1b[2K");
        }
        let terminal_width = terminal_width();
        let wrap_width = terminal_width.saturating_sub(4).max(1);
        let wrapped = wrap_markdown_line(&self.line, wrap_width);
        let prefix = if !self.rendered {
            format!("  {} ", accent_bold("●"))
        } else {
            "  ".to_string()
        };
        for (index, line) in wrapped.iter().enumerate() {
            if index > 0 {
                print!("\r\n  ");
            }
            if index == 0 {
                print!("{prefix}");
            }
            print!("{line}");
        }
        if newline {
            print!("\r\n");
        }
        if !self.rendered {
            self.rendered = true;
        }
        self.line.clear();
    }

    /// Terminate the assistant block, restoring the default foreground.
    pub fn finish(&mut self) {
        if !self.started {
            return;
        }
        if !self.suppress_code_blocks && !self.pending_code_fence.is_empty() {
            for buffered in std::mem::take(&mut self.pending_code_fence) {
                self.output_raw_line(&buffered, true);
            }
        } else {
            self.pending_code_fence.clear();
        }
        if !self.line.is_empty() {
            let in_block = self.in_code_block && self.suppress_code_blocks;
            if !in_block {
                self.render_line(false);
                print!("\r\n");
            } else {
                self.line.clear();
            }
        }
        if self.rendered {
            if colors_enabled() {
                print!("{RESET}");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkdownStyle {
    Plain,
    Bold,
    Italic,
    Code,
    Heading,
    Dim,
}

#[cfg(test)]
fn render_markdown_line(line: &str) -> String {
    markdown_segments(line)
        .into_iter()
        .map(|(text, style)| {
            let mut rendered = String::new();
            append_markdown_segment(&mut rendered, &text, style);
            rendered
        })
        .collect()
}

fn wrap_markdown_line(line: &str, max_width: usize) -> Vec<String> {
    let segments = markdown_segments(line);
    let mut words: Vec<(Vec<(String, MarkdownStyle)>, usize)> = Vec::new();
    let mut parts: Vec<(String, MarkdownStyle)> = Vec::new();
    let mut part = String::new();
    let mut part_style = MarkdownStyle::Plain;
    let mut word_width = 0;
    let mut has_word = false;

    let flush_part =
        |parts: &mut Vec<(String, MarkdownStyle)>, part: &mut String, style: MarkdownStyle| {
            if !part.is_empty() {
                parts.push((std::mem::take(part), style));
            }
        };
    let flush_word = |words: &mut Vec<(Vec<(String, MarkdownStyle)>, usize)>,
                      parts: &mut Vec<(String, MarkdownStyle)>,
                      width: &mut usize,
                      has_word: &mut bool| {
        if *has_word {
            words.push((std::mem::take(parts), *width));
            *width = 0;
            *has_word = false;
        }
    };

    for (text, style) in segments {
        for ch in text.chars() {
            if ch.is_whitespace() {
                flush_part(&mut parts, &mut part, part_style);
                flush_word(&mut words, &mut parts, &mut word_width, &mut has_word);
                continue;
            }
            if part_style != style {
                flush_part(&mut parts, &mut part, part_style);
                part_style = style;
            }
            part.push(ch);
            word_width += UnicodeWidthChar::width(ch).unwrap_or(0);
            has_word = true;
        }
    }
    flush_part(&mut parts, &mut part, part_style);
    flush_word(&mut words, &mut parts, &mut word_width, &mut has_word);

    if words.is_empty() {
        return vec![String::new()];
    }

    let max_width = max_width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for (parts, word_width) in words {
        let space_width = usize::from(current_width > 0);
        if current_width > 0 && current_width + space_width + word_width > max_width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        } else if current_width > 0 {
            current.push(' ');
            current_width += 1;
        }
        for (text, style) in parts {
            append_markdown_segment(&mut current, &text, style);
        }
        current_width += word_width;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn markdown_segments(line: &str) -> Vec<(String, MarkdownStyle)> {
    let trimmed = line.trim();
    if matches!(trimmed, "---" | "***" | "___") {
        return vec![("─".repeat(48), MarkdownStyle::Dim)];
    }

    let (body, heading) = heading_body(line);
    let (body, heading_style) = if heading {
        (body, MarkdownStyle::Heading)
    } else {
        (body, MarkdownStyle::Plain)
    };
    let mut output = Vec::new();
    let mut current = heading_style;
    let mut segment = String::new();
    let mut chars = body.chars().peekable();
    let bullet_prefix = body.starts_with("* ") || body.starts_with("- ") || body.starts_with("+ ");

    while let Some(ch) = chars.next() {
        let marker = if ch == '*' && chars.peek() == Some(&'*') {
            chars.next();
            Some((2, MarkdownStyle::Bold))
        } else if ch == '`' {
            Some((1, MarkdownStyle::Code))
        } else if ch == '*'
            && !(bullet_prefix
                && output.is_empty()
                && segment.is_empty()
                && chars.peek() == Some(&' '))
        {
            Some((1, MarkdownStyle::Italic))
        } else {
            None
        };
        if let Some((marker_len, style)) = marker {
            let closes = current == style;
            if !closes && !has_closing_marker(&chars, ch, marker_len) {
                segment.push(ch);
                if marker_len == 2 {
                    segment.push('*');
                }
                continue;
            }
            if !segment.is_empty() {
                output.push((std::mem::take(&mut segment), current));
            }
            current = if closes { heading_style } else { style };
        } else {
            segment.push(ch);
        }
    }
    if !segment.is_empty() {
        output.push((segment, current));
    }
    output
}

fn heading_body(line: &str) -> (&str, bool) {
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    if (1..=4).contains(&hashes) && line.as_bytes().get(hashes) == Some(&b' ') {
        (line[hashes + 1..].trim_start(), true)
    } else {
        (line, false)
    }
}

fn has_closing_marker(
    chars: &std::iter::Peekable<std::str::Chars<'_>>,
    marker: char,
    marker_len: usize,
) -> bool {
    let lookahead = chars.clone().collect::<String>();
    if marker_len == 2 {
        lookahead.contains("**")
    } else {
        lookahead.contains(marker)
    }
}

fn append_markdown_segment(output: &mut String, text: &str, style: MarkdownStyle) {
    if text.is_empty() {
        return;
    }
    if !colors_enabled() || style == MarkdownStyle::Plain {
        output.push_str(text);
        return;
    }
    match style {
        MarkdownStyle::Plain => output.push_str(text),
        MarkdownStyle::Bold => {
            output.push_str(&format!(
                "{}{}{}{}",
                SetAttribute(Attribute::Bold),
                text,
                SetAttribute(Attribute::Reset),
                ResetColor
            ));
        }
        MarkdownStyle::Italic => {
            output.push_str(&format!(
                "{}{}{}{}",
                SetAttribute(Attribute::Italic),
                SetAttribute(Attribute::Dim),
                text,
                SetAttribute(Attribute::Reset)
            ));
        }
        MarkdownStyle::Code => {
            output.push_str(&format!(
                "{}{}{}{}",
                SetForegroundColor(Color::Rgb {
                    r: 29,
                    g: 161,
                    b: 242
                }),
                text,
                ResetColor,
                SetAttribute(Attribute::Reset)
            ));
        }
        MarkdownStyle::Heading => {
            let (r, g, b) = palette().accent;
            output.push_str(&format!(
                "{}{}{}{}{}",
                SetForegroundColor(Color::Rgb { r, g, b }),
                SetAttribute(Attribute::Bold),
                text,
                SetAttribute(Attribute::Reset),
                ResetColor
            ));
        }
        MarkdownStyle::Dim => output.push_str(&dim(text)),
    }
}

/// Produce the user-facing activity label for one model tool call.
pub fn tool_status(name: &str, args: &serde_json::Value) -> String {
    let argument = |key: &str| {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    match name {
        "read_file" => format!("Reading {}...", argument("path")),
        "write_file" | "edit_file" => format!("⚡ Updating {}", argument("path")),
        "delete_file" => format!("Deleting {}...", argument("path")),
        "list_dir" => format!(
            "Searching {}...",
            if argument("path").is_empty() {
                "."
            } else {
                argument("path")
            }
        ),
        "file_search" => format!(
            "Searching {}...",
            if !argument("pattern").is_empty() {
                argument("pattern")
            } else {
                argument("path")
            }
        ),
        "grep_search" => format!(
            "Searching {}...",
            if !argument("query").is_empty() {
                argument("query")
            } else {
                argument("path")
            }
        ),
        "run_command" => format!("Running `{}`...", argument("command")),
        "view_git_diff" => "Checking git diff...".to_string(),
        other => format!("Running {other}..."),
    }
}

/// If a line from a running command mentions a local server URL (e.g. `http://localhost:...`
/// or `http://127.0.0.1:...`), return a formatted `✓ Local preview ready at <url>` status.
pub fn local_preview_status(line: &str) -> Option<String> {
    for prefix in ["http://localhost", "http://127.0.0.1"] {
        if let Some(pos) = line.find(prefix) {
            let candidate = &line[pos..];
            let end = candidate
                .find(|c: char| {
                    c.is_whitespace() || c == '"' || c == '\'' || c == '`' || c == ')' || c == ']'
                })
                .unwrap_or(candidate.len());
            let url = candidate[..end].trim_end_matches('.');
            if !url.is_empty() {
                let msg = format!("✓ Local preview ready at {url}");
                return Some(if colors_enabled() {
                    paint_bold(&msg, palette().ok)
                } else {
                    msg
                });
            }
        }
    }
    None
}

/// Print a complete (non-streamed) assistant message with the same styling.
pub fn print_assistant_message(text: &str) {
    let mut renderer = StreamRenderer::new();
    renderer.push(text);
    renderer.finish();
}

// ---------------------------------------------------------------------------
// Tool cards
// ---------------------------------------------------------------------------

/// Primary argument used in a tool card headline.
#[allow(dead_code)]
fn card_detail(tool: &str, args: &serde_json::Value) -> String {
    let s = |key: &str| {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match tool {
        "list_dir" => {
            let p = s("path");
            if p.is_empty() {
                ".".to_string()
            } else {
                p
            }
        }
        "file_search" => format!("pattern={}", s("pattern")),
        "grep_search" => format!("query={}", s("query")),
        "run_command" => s("command"),
        "view_git_diff" => "working tree".to_string(),
        "inspect_ui" => s("target_url_or_file"),
        _ => s("path"),
    }
}

/// Render the opening rule of a tool card:
/// `╭─ [READ_FILE] src/main.rs ───────────────`
#[allow(dead_code)]
pub fn tool_card_header(tool: &str, args: &serde_json::Value) -> String {
    let label = format!("[{}]", tool.to_uppercase());
    let detail = card_detail(tool, args);
    let plain = if detail.is_empty() {
        label.clone()
    } else {
        format!("{label} {detail}")
    };
    let used = plain.chars().count() + 4; // "╭─ " + " "
    let dashes = CARD_WIDTH.saturating_sub(used).max(2);
    format!(
        "{} {} {}",
        accent_bold("╭─"),
        accent_bold(&plain),
        accent(&"─".repeat(dashes))
    )
}

/// Detect the active terminal width in columns, falling back to 80.
pub fn terminal_width() -> usize {
    crossterm::terminal::size()
        .map(|(width, _)| width as usize)
        .unwrap_or(80)
}

/// Compute visible character cell width excluding ANSI color/style escapes.
pub fn visible_width(s: &str) -> usize {
    let mut width = 0;
    let mut in_escape = false;
    for ch in s.chars() {
        if ch == '\x1b' {
            in_escape = true;
        } else if in_escape {
            if ch == 'm' {
                in_escape = false;
            }
        } else {
            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        }
    }
    width
}

/// Render a single-line success step with an emerald/green icon: `✓ <message>`.
pub fn emit_step_success(msg: &str) {
    if colors_enabled() {
        println!("  {} {msg}", paint_bold("✓", palette().ok));
    } else {
        println!("  ✓ {msg}");
    }
}

/// Render a single-line action step with an electric cyan icon: `⚡ <message>`.
pub fn emit_step_action(msg: &str) {
    if colors_enabled() {
        println!("  {} {msg}", paint_bold("⚡", palette().accent));
    } else {
        println!("  ⚡ {msg}");
    }
}

/// Render a single-line failure step with a coral red icon: `✖ <message>`.
pub fn emit_step_failure(msg: &str) {
    if colors_enabled() {
        println!("  {} {msg}", paint_bold("✖", palette().err));
    } else {
        println!("  ✖ {msg}");
    }
}

/// Render the closing rule of a tool card along with its outcome.
#[allow(dead_code)]
pub fn tool_card_footer(ok: bool, detail: &str) -> String {
    if ok {
        format!("{} {} {}", accent_bold("╰─"), ok_text("✔"), detail)
    } else {
        format!("{} {} {}", err_text("╰─"), err_text("✖"), err_text(detail))
    }
}

#[allow(dead_code)]
fn ok_text(s: &str) -> String {
    paint_bold(s, palette().ok)
}

/// Emit a tool card header directly to stdout.
pub fn emit_tool_header(_tool: &str, _args: &serde_json::Value) {
    // Suppressed in favor of clean single-line status steps
}

/// Emit a tool outcome directly to stdout as a clean single-line status step.
pub fn emit_tool_footer(ok: bool, detail: &str) {
    if !ok {
        emit_step_failure(detail);
        return;
    }
    let d = detail.trim();
    if d.starts_with("Creating ")
        || d.starts_with("Updating ")
        || d.starts_with("Editing ")
        || d.starts_with('⚡')
    {
        let text = d.trim_start_matches('⚡').trim_start();
        emit_step_action(text);
    } else {
        let text = d.trim_start_matches('✓').trim_start();
        emit_step_success(text);
    }
}

/// Dedicated, high-contrast Electric Cyan bordered prompt card for sensitive action approvals.
pub fn render_action_card(title: &str, action_lines: &[&str]) -> String {
    let width = 66.min(terminal_width().saturating_sub(4)).max(46);
    let inner_width = width.saturating_sub(4);
    let mut out = String::new();

    let header_title = format!("╭─ {} ", title);
    let dashes = width.saturating_sub(header_title.chars().count() + 1).max(2);
    out.push_str(&format!(
        "\n{}{}{}\n",
        accent_bold(&header_title),
        accent(&"─".repeat(dashes)),
        accent_bold("╮")
    ));

    for line in action_lines {
        let wrapped = wrap_markdown_line(line, inner_width);
        for w in wrapped {
            let plain_len = visible_width(&w);
            let pad = inner_width.saturating_sub(plain_len);
            out.push_str(&format!(
                "{}  {}{}{}\n",
                accent_bold("│"),
                w,
                " ".repeat(pad),
                accent_bold("│")
            ));
        }
    }

    out.push_str(&format!(
        "{}  {}{}\n",
        accent_bold("│"),
        " ".repeat(inner_width),
        accent_bold("│")
    ));

    let options = format!(
        "{} Yes   {} No   {} Always allow for this session",
        accent_bold("[y]"),
        err_text("[n]"),
        accent_bold("[a]")
    );
    let plain_opt = "[y] Yes   [n] No   [a] Always allow for this session";
    let pad = inner_width.saturating_sub(plain_opt.chars().count());
    out.push_str(&format!(
        "{}  {}{}{}\n",
        accent_bold("│"),
        options,
        " ".repeat(pad),
        accent_bold("│")
    ));

    out.push_str(&format!(
        "{}{}\n\n",
        accent_bold("╰"),
        accent(&"─".repeat(width.saturating_sub(1)))
    ));

    out
}

/// Highlighted Electric Cyan callout card for AI clarifying questions.
pub fn render_question_card(question: &str) -> String {
    let width = 66.min(terminal_width().saturating_sub(4)).max(46);
    let inner_width = width.saturating_sub(4);
    let mut out = String::new();

    let header_title = "╭─ QUESTION ";
    let dashes = width.saturating_sub(header_title.chars().count() + 1).max(2);
    out.push_str(&format!(
        "\n{}{}{}\n",
        accent_bold(header_title),
        accent(&"─".repeat(dashes)),
        accent_bold("╮")
    ));

    for line in question.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let wrapped = wrap_markdown_line(trimmed, inner_width);
        for w in wrapped {
            let plain_len = visible_width(&w);
            let pad = inner_width.saturating_sub(plain_len);
            out.push_str(&format!(
                "{}  {}{}{}\n",
                accent_bold("│"),
                w,
                " ".repeat(pad),
                accent_bold("│")
            ));
        }
    }

    out.push_str(&format!(
        "{}{}\n\n",
        accent_bold("╰"),
        accent(&"─".repeat(width.saturating_sub(1)))
    ));

    out
}

// ---------------------------------------------------------------------------
// Thinking spinner
// ---------------------------------------------------------------------------

/// Electric Neon Cyan (`#00E5FF`) — the glowing glyph and wave dots.
const NEON_CYAN: (u8, u8, u8) = (0, 229, 255);

/// Braille glyph frames — one step per 80 ms tick.
const BRAILLE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Glowing wave-dot frames — the bright dot travels left to right.
const WAVE_FRAMES: [&str; 7] = ["·..", ".·.", "..·", "···", "●··", "·●·", "··●"];

/// Pre-render the full animation loop of neon-cyan `glyph dots` pairs.
///
/// The glyph (period 10) and the wave dots (period 7) run at different
/// cadences, so the loop is their least common multiple — 70 frames ≈ 5.6 s at
/// the 80 ms tick — after which the sequence repeats exactly. The action status
/// and live elapsed counter ride along in the *message* instead (see
/// [`spinner_message`]) so the caller can refresh them from a background task.
fn thinking_frames() -> &'static [String] {
    static FRAMES: OnceLock<Vec<String>> = OnceLock::new();
    FRAMES.get_or_init(|| {
        let total = BRAILLE_FRAMES.len() * WAVE_FRAMES.len();
        (0..total)
            .map(|f| {
                let glyph = BRAILLE_FRAMES[f % BRAILLE_FRAMES.len()];
                let dots = WAVE_FRAMES[f % WAVE_FRAMES.len()];
                format!(
                    "{} {}",
                    paint(glyph, NEON_CYAN),
                    paint_bold(dots, NEON_CYAN)
                )
            })
            .collect()
    })
}

/// Build the live status message with its elapsed time.
pub fn spinner_message(status: &str, elapsed: Duration) -> String {
    format!(
        "{} {}",
        paint(status, NEON_CYAN),
        dim(&format!("· {}s", elapsed.as_secs()))
    )
}

/// An animated status spinner with a live elapsed-time suffix.
///
/// A glowing neon-cyan braille glyph plus a travelling wave of dots advances
/// every 80 ms via [`ProgressBar::enable_steady_tick`], so the animation keeps
/// moving even while the turn is blocked on the network. `message` seeds the
/// trailing label; the caller refreshes it from a background task with
/// [`spinner_message`].
pub fn spinner(message: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    let frames: Vec<&str> = thinking_frames().iter().map(String::as_str).collect();
    let style = ProgressStyle::with_template("  {spinner} {msg}")
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .tick_strings(&frames);
    pb.set_style(style);
    pb.set_message(message.to_string());
    pb.enable_steady_tick(Duration::from_millis(80));
    pb
}

/// Clear a spinner completely, removing any residual line artifacts from the terminal.
#[allow(dead_code)]
pub fn clear_spinner(pb: &ProgressBar) {
    pb.finish_and_clear();
    print!("\r\x1b[2K");
    let _ = std::io::stdout().flush();
}

// ---------------------------------------------------------------------------
// Footers / analytics
// ---------------------------------------------------------------------------

/// The per-turn completion footer:
/// `  ✻ Completed in 12.4s · done 03:04 PM · ↑ 1,204 tok ↓ 356 tok ≈ $0.0004`
pub fn print_turn_footer(
    elapsed: Duration,
    prompt_tokens: u32,
    completion_tokens: u32,
    cost: f64,
    model: &str,
) {
    let done = chrono::Local::now().format("%I:%M %p");
    let line = format!(
        "  ✻ {} · completed in {:.1}s · done {} · ↑ {} tok ↓ {} tok ≈ ${:.4}",
        model,
        elapsed.as_secs_f64(),
        done,
        human_count(prompt_tokens as u64),
        human_count(completion_tokens as u64),
        cost
    );
    println!("{}", dim(&line));
    let _ = std::io::stdout().flush();
}

/// Session analytics block used by `/usage` and the exit summary.
pub fn print_session_summary(
    turns: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cost: f64,
    elapsed: Duration,
    model: &str,
) {
    let title = format!("[USAGE] {model}");
    let dashes = CARD_WIDTH.saturating_sub(title.chars().count() + 4).max(2);
    render_block(|out| {
        let _ = writeln!(
            out,
            "{} {} {}",
            accent_bold("╭─"),
            accent_bold(&title),
            accent(&"─".repeat(dashes))
        );
        let row = |out: &mut dyn Write, label: &str, value: String| {
            let _ = writeln!(out, "{}  {:<15} {}", accent("│"), label, value);
        };
        row(out, "turns", turns.to_string());
        row(out, "input tokens", human_count(prompt_tokens));
        row(out, "output tokens", human_count(completion_tokens));
        row(
            out,
            "total tokens",
            human_count(prompt_tokens + completion_tokens),
        );
        row(out, "est. cost", format!("${cost:.4}"));
        row(out, "wall time", format!("{:.1}s", elapsed.as_secs_f64()));
        let _ = writeln!(out, "{}", accent_bold("╰─"));
    });
}

pub fn print_usage_dashboard(
    model: &str,
    profile: Option<&str>,
    turns: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cost: f64,
    context_tokens: u64,
    context_limit: u64,
    rate_limits: &crate::api::client::RateLimitSnapshot,
) {
    let total = prompt_tokens.saturating_add(completion_tokens);
    let context_limit = context_limit.max(1);
    let used = context_tokens.min(context_limit);
    let percent = used as f64 / context_limit as f64 * 100.0;
    let filled = (used.saturating_mul(24) / context_limit) as usize;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(24 - filled));
    let source = profile
        .map(|label| format!("{label} [User]"))
        .unwrap_or_else(|| "Built-in credentials".to_string());
    let quota =
        if rate_limits.remaining_requests.is_none() && rate_limits.remaining_tokens.is_none() {
            "Unlimited / Pay-as-you-go".to_string()
        } else {
            format!(
                "{} requests · {} tokens{}",
                rate_limits.remaining_requests.as_deref().unwrap_or("—"),
                rate_limits.remaining_tokens.as_deref().unwrap_or("—"),
                rate_limits
                    .reset
                    .as_deref()
                    .map(|reset| format!(" · reset {reset}"))
                    .unwrap_or_default()
            )
        };

    println!("{}", accent_bold("Usage & quota"));
    println!("  Model       {} · {}", accent_bold(model), source);
    println!(
        "  Session     {} turns · {} input · {} output · {} total tokens · ${cost:.4}",
        turns,
        human_count(prompt_tokens),
        human_count(completion_tokens),
        human_count(total)
    );
    println!(
        "  Context     [{}] {} / {} tokens ({:.1}% used · {} remaining)",
        paint(&bar, palette().accent),
        human_count(used),
        human_count(context_limit),
        percent,
        human_count(context_limit.saturating_sub(used))
    );
    println!("  Quota       {quota}");
}

/// Context-pressure gauge shown before each turn.
pub fn print_context_gauge(weight_bytes: usize, messages: usize) {
    let approx_tokens = weight_bytes / 4;
    println!(
        "{}",
        dim(&format!(
            "  context: {} messages · ≈{} tokens",
            messages,
            human_count(approx_tokens as u64)
        ))
    );
}

pub fn print_execution_mode(mode: &str) {
    println!("{}", dim(&format!("  mode: {mode} · Shift+Tab to cycle")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_cycling_wraps_around() {
        let first = palette().name;
        for _ in 0..THEMES.len() {
            cycle_theme();
        }
        assert_eq!(palette().name, first);
        assert!(set_theme("neon amber").is_some());
        assert_eq!(palette().name, "Solar Amber");
        assert!(set_theme("does-not-exist").is_none());
        assert!(set_theme(DEFAULT_THEME).is_some());
    }

    #[test]
    fn banner_gradient_reaches_all_cyberpunk_color_stops() {
        assert_eq!(
            banner_rgb(0, 101),
            Color::Rgb {
                r: 0,
                g: 229,
                b: 255
            }
        );
        assert_eq!(
            banner_rgb(35, 101),
            Color::Rgb {
                r: 56,
                g: 189,
                b: 248
            }
        );
        assert_eq!(
            banner_rgb(72, 101),
            Color::Rgb {
                r: 0,
                g: 95,
                b: 135
            }
        );
        assert_eq!(
            banner_rgb(100, 101),
            Color::Rgb {
                r: 0,
                g: 135,
                b: 175
            }
        );
    }

    #[test]
    fn pixel_banner_uses_the_supplied_six_rows_and_an_offset_shadow() {
        let banner = pixel_banner();
        assert_eq!(banner.len(), BANNER_ART.len());
        assert!(banner
            .iter()
            .all(|row| row.len() == BANNER_ART[4].chars().count()));
        assert!(BANNER_ART[0].starts_with("██████╗"));
        assert!(BANNER_ART.iter().all(|row| !row.contains("▀▀██")));
        assert!(banner.iter().flatten().any(|pixel| *pixel == '█'));
        assert!(banner
            .iter()
            .flatten()
            .any(|pixel| matches!(pixel, '▒' | '░')));
    }

    #[test]
    fn wide_banner_fills_terminal_width_with_subtle_glitch_marks() {
        let mut output = Vec::new();
        write_pixel_banner(&mut output, 100, false);
        let output = String::from_utf8(output).unwrap();
        let lines = output.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), BANNER_ART.len());
        assert!(lines.iter().all(|line| line.chars().count() == 100));
        assert!(lines.iter().any(|line| line.contains('.')));
        assert!(lines.iter().any(|line| line.contains('_')));
        assert!(lines.iter().any(|line| line.contains('░')));
    }

    #[test]
    fn banner_layout_uses_compact_only_for_known_narrow_terminals() {
        assert_eq!(banner_layout(Some(0)), (0, false));
        assert_eq!(banner_layout(Some(57)), (57, true));
        assert_eq!(banner_layout(Some(58)), (58, false));
        assert_eq!(banner_layout(Some(120)), (120, false));
        assert_eq!(banner_layout(None), (80, false));
    }

    #[test]
    fn banner_accents_match_the_requested_layout() {
        let mut output = Vec::new();
        write_centered_tagline(&mut output, 100, false);
        write_banner_anchor(&mut output, 100, false);
        let output = String::from_utf8(output).unwrap();
        let expected = format!(
            "─── /// ─── Autonomous Terminal Coding Runtime  •  v{} ─── \\\\\\ ───",
            env!("CARGO_PKG_VERSION")
        );
        assert!(output.contains(&expected));
        assert!(output.contains("─────── ✦ ───────"));
    }

    #[test]
    fn stream_renderer_marks_started_after_first_chunk() {
        let mut r = StreamRenderer::new();
        assert!(!r.started());
        r.push("first\nsecond");
        assert!(r.started());
    }

    #[test]
    fn human_count_groups_thousands() {
        assert_eq!(human_count(1), "1");
        assert_eq!(human_count(1204), "1,204");
        assert_eq!(human_count(1_000_000), "1,000,000");
    }

    #[test]
    fn thinking_frames_rotate_glyph_and_dots() {
        // Tests run without a tty, so colour codes are suppressed.
        let frames = thinking_frames();
        // Full loop = lcm of the glyph (10) and dots (7) cadences.
        assert_eq!(frames.len(), 10 * 7);
        assert_eq!(frames[0], "⠋ ·..");
        // 32 frames in: the glyph advances two steps, the wave three.
        assert_eq!(frames[32], "⠹ ●··");
        // Seamless wrap: the last frame leads straight back into the first.
        assert_eq!(frames[frames.len() - 1], "⠏ ··●");
    }

    #[test]
    fn spinner_message_uses_action_and_elapsed() {
        // Colour is suppressed in tests, so the message is plain text.
        assert_eq!(
            spinner_message("Thinking...", Duration::from_secs(4)),
            "Thinking... · 4s"
        );
    }

    #[test]
    fn markdown_inline_syntax_is_rendered_without_markers() {
        let rendered = render_markdown_line("### A **bold** *soft* `code` heading");
        assert_eq!(rendered, "A bold soft code heading");
        assert_eq!(
            render_markdown_line("* item with **bold**"),
            "* item with bold"
        );
        assert_eq!(render_markdown_line("---"), "─".repeat(48));
    }

    #[test]
    fn markdown_wrapping_breaks_only_at_word_boundaries() {
        assert_eq!(
            wrap_markdown_line(
                "Virat Kumar is a systems programmer and AI tooling engineer",
                20
            ),
            [
                "Virat Kumar is a",
                "systems programmer",
                "and AI tooling",
                "engineer"
            ]
        );
    }

    #[test]
    fn markdown_wrapping_preserves_inline_styles_and_terminal_cell_width() {
        assert_eq!(
            wrap_markdown_line("one **two three** four", 7),
            ["one two", "three", "four"]
        );
        assert_eq!(wrap_markdown_line("界 x", 3), ["界", "x"]);
    }

    #[test]
    fn tool_status_describes_the_specific_action() {
        let args = serde_json::json!({"path": "src/main.rs"});
        assert_eq!(tool_status("read_file", &args), "Reading src/main.rs...");
        assert_eq!(tool_status("edit_file", &args), "⚡ Updating src/main.rs");
        assert_eq!(tool_status("custom_tool", &args), "Running custom_tool...");
        let search = serde_json::json!({"path": "src", "pattern": "*.rs"});
        assert_eq!(tool_status("file_search", &search), "Searching *.rs...");
    }

    #[test]
    fn local_preview_status_extracts_loopback_urls() {
        assert_eq!(
            local_preview_status("Local: http://localhost:3000/"),
            Some("✓ Local preview ready at http://localhost:3000/".to_string())
        );
        assert_eq!(
            local_preview_status("Server ready at http://127.0.0.1:8080."),
            Some("✓ Local preview ready at http://127.0.0.1:8080".to_string())
        );
        assert_eq!(
            local_preview_status("Server ready at https://example.com"),
            None
        );
    }
}
