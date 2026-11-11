//! # Pulse — terminal presentation layer
//!
//! Everything the user sees funnels through this module: the typographic
//! `PULSE` wordmark, the reverse-video input band, the animated neon-cyan
//! thinking spinner (rotating flavor verbs + glowing wave dots), streamed
//! assistant output, coloured tool cards and the per-turn `✻ Brewed for …`
//! footer.
//!
//! Colour is emitted as **24-bit truecolor ANSI** (`\x1b[38;2;r;g;bm`) and is
//! suppressed automatically when stdout is not a terminal or `NO_COLOR` is set,
//! so piping Pulse into a file or another program stays clean.

pub mod diff;

pub use diff::print_diff;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};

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

/// `Electric Cyan`, `Neon Amber`, `Emerald` — cycled by `/theme`.
pub const THEMES: [Palette; 3] = [
    Palette {
        name: "Electric Cyan",
        accent: (0, 229, 255),
        dim: (77, 208, 225),
        ok: (0, 230, 118),
        warn: (255, 214, 0),
        err: (255, 23, 68),
    },
    Palette {
        name: "Neon Amber",
        accent: (255, 179, 0),
        dim: (255, 213, 128),
        ok: (0, 230, 118),
        warn: (255, 171, 0),
        err: (255, 61, 0),
    },
    Palette {
        name: "Emerald",
        accent: (0, 230, 118),
        dim: (129, 199, 132),
        ok: (0, 230, 118),
        warn: (255, 214, 0),
        err: (255, 23, 68),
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
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
    })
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
        Some(reference.rsplit('/').next().unwrap_or(reference).to_string())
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

/// The multi-line FIGlet wordmark, painted in the primary accent (Electric Cyan
/// `#00E5FF` on the default theme).
const PULSE_LOGO: &str = r"____  _   _ _     ____  _____
|  _ \| | | | |   / ___|| ____|
| |_) | | | | |   \___ \|  _|
|  __/| |_| | |___ ___) | |___|
|_|    \___/|_____|____/|_____|";

/// Print the typographic startup banner.
///
/// ```text
///   ____  _   _ _     ____  _____
///   |  _ \| | | | |   / ___|| ____|
///   | |_) | | | | |   \___ \|  _|
///   |  __/| |_| | |___ ___) | |___|
///   |_|    \___/|_____|____/|_____|
///   Autonomous Terminal Coding Runtime · v0.2.0
///
///   active   Gemini (gemini-2.5-flash) online (200) · 84ms  [FreeLLMAPI offline -> switched to Gemini]
///   url      https://generativelanguage.googleapis.com/v1beta/openai
///   cwd      /Users/workspace/project
///   branch   main · stack Rust · theme Electric Cyan
/// ```
pub fn print_banner(cfg: &AppConfig, status: &ProviderStatus) {
    let branch = git_branch(&cfg.project_root).unwrap_or_else(|| "no-git".to_string());
    let stacks = detect_stack(&cfg.project_root).join(", ");
    let label = |name: &str| accent(&format!("{name:<width$}", width = LABEL_W));

    // Active provider: `Gemini (gemini-2.5-flash) · online (200) · 84ms [note]`.
    let model = format!("{} ({})", status.label, status.model);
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

    render_block(|out| {
        let _ = writeln!(out);
        for line in PULSE_LOGO.lines() {
            let _ = writeln!(out, "  {}", accent_bold(line));
        }
        let _ = writeln!(
            out,
            "  {}",
            dim(&format!(
                "Autonomous Terminal Coding Runtime · v{}",
                env!("CARGO_PKG_VERSION")
            ))
        );
        let _ = writeln!(out);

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
            dim(&format!("{branch} · stack {stacks} · theme {}", palette().name))
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}",
            dim("  type a request · /help for commands · Ctrl+C cancels · Ctrl+D exits")
        );
        let _ = writeln!(out);
    });
}

// ---------------------------------------------------------------------------
// Prompt, input band & guide ribbon
// ---------------------------------------------------------------------------

/// The line-editor prompt: a cyan `❯` glyph.
pub fn prompt_string(_cfg: &AppConfig) -> String {
    format!("{} ", accent_bold("❯"))
}

/// Echo a submitted query inside a full-width reverse-video band.
pub fn print_input_band(query: &str) {
    if !colors_enabled() {
        println!("❯ {query}");
        return;
    }
    println!(
        "\x1b[48;5;236m {}\x1b[48;5;236m\x1b[1m\x1b[97m {} \x1b[K{RESET}",
        paint_bold("❯", palette().accent),
        query
    );
}

/// The guide ribbon rendered under the input band.
pub fn print_ribbon(vibe: bool) {
    let mode = if vibe { "auto mode on" } else { "auto mode off" };
    println!(
        "{}",
        dim(&format!("  ▸▸ {mode} (shift+tab to cycle) · esc to interrupt"))
    );
}

/// A dimmed hint line.
pub fn print_hint(msg: &str) {
    println!("{}", dim(&format!("  {msg}")));
}

// ---------------------------------------------------------------------------
// Assistant stream rendering
// ---------------------------------------------------------------------------

/// Renders streamed assistant prose with a leading cyan bullet and a clean
/// three-space indent on every continuation line.
pub struct StreamRenderer {
    started: bool,
}

impl Default for StreamRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamRenderer {
    pub fn new() -> Self {
        Self { started: false }
    }

    /// Whether any output has been written yet.
    pub fn started(&self) -> bool {
        self.started
    }

    /// Append a streamed chunk.
    pub fn push(&mut self, chunk: &str) {
        let mut out = String::new();
        for ch in chunk.chars() {
            if !self.started {
                out.push_str(&format!("{} ", accent_bold("●")));
                if colors_enabled() {
                    out.push_str("\x1b[97m");
                }
                self.started = true;
            }
            if ch == '\n' {
                out.push('\n');
                out.push_str("   ");
            } else {
                out.push(ch);
            }
        }
        print!("{out}");
        let _ = std::io::stdout().flush();
    }

    /// Terminate the assistant block, restoring the default foreground.
    pub fn finish(&mut self) {
        if self.started {
            if colors_enabled() {
                print!("{RESET}");
            }
            println!();
        }
    }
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
pub fn tool_card_header(tool: &str, args: &serde_json::Value) -> String {
    let label = format!("[{}]", tool.to_uppercase());
    let detail = card_detail(tool, args);
    let plain = if detail.is_empty() { label.clone() } else { format!("{label} {detail}") };
    let used = plain.chars().count() + 4; // "╭─ " + " "
    let dashes = CARD_WIDTH.saturating_sub(used).max(2);
    format!("{} {} {}", accent_bold("╭─"), accent_bold(&plain), accent(&"─".repeat(dashes)))
}

/// Render the closing rule of a tool card along with its outcome.
pub fn tool_card_footer(ok: bool, detail: &str) -> String {
    if ok {
        format!("{} {} {}", accent_bold("╰─"), ok_text("✔"), detail)
    } else {
        format!("{} {} {}", err_text("╰─"), err_text("✖"), err_text(detail))
    }
}

fn ok_text(s: &str) -> String {
    paint_bold(s, palette().ok)
}

/// Emit a tool card header directly to stdout.
pub fn emit_tool_header(tool: &str, args: &serde_json::Value) {
    println!("{}", tool_card_header(tool, args));
}

/// Emit a tool card footer directly to stdout.
pub fn emit_tool_footer(ok: bool, detail: &str) {
    println!("{}", tool_card_footer(ok, detail));
}

// ---------------------------------------------------------------------------
// Thinking spinner
// ---------------------------------------------------------------------------

/// Electric Neon Cyan (`#00E5FF`) — the glowing glyph and wave dots.
const NEON_CYAN: (u8, u8, u8) = (0, 229, 255);

/// Playful status verbs rotated by the background ticker while a turn is in
/// flight. A fresh verb lands on the bar roughly once a second.
pub const THINKING_VERBS: [&str; 10] = [
    "Brewing",
    "Cooking",
    "Vibing",
    "Crafting code",
    "Simulating",
    "Analyzing diffs",
    "Pondering",
    "Wiring components",
    "Thinking",
    "Polishing syntax",
];

/// Braille glyph frames — one step per 80 ms tick.
const BRAILLE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Glowing wave-dot frames — the bright dot travels left to right.
const WAVE_FRAMES: [&str; 7] = ["·..", ".·.", "..·", "···", "●··", "·●·", "··●"];

/// Pre-render the full animation loop of neon-cyan `glyph dots` pairs.
///
/// The glyph (period 10) and the wave dots (period 7) run at different
/// cadences, so the loop is their least common multiple — 70 frames ≈ 5.6 s at
/// the 80 ms tick — after which the sequence repeats exactly. The rotating verb
/// and the live elapsed counter ride along in the *message* instead (see
/// [`spinner_message`]) so the caller can refresh them from a background task.
fn thinking_frames() -> &'static [String] {
    static FRAMES: OnceLock<Vec<String>> = OnceLock::new();
    FRAMES.get_or_init(|| {
        let total = BRAILLE_FRAMES.len() * WAVE_FRAMES.len();
        (0..total)
            .map(|f| {
                let glyph = BRAILLE_FRAMES[f % BRAILLE_FRAMES.len()];
                let dots = WAVE_FRAMES[f % WAVE_FRAMES.len()];
                format!("{} {}", paint(glyph, NEON_CYAN), paint_bold(dots, NEON_CYAN))
            })
            .collect()
    })
}

/// Build the live status message: a rotating flavor verb plus the elapsed
/// counter, e.g. `Brewing... · Thought for 4s`.
pub fn spinner_message(verb: &str, elapsed: Duration) -> String {
    format!(
        "{} {}",
        paint(&format!("{verb}..."), NEON_CYAN),
        dim(&format!("· Thought for {}s", elapsed.as_secs()))
    )
}

/// An animated "thinking" spinner: `⠋ ··· Brewing... · Thought for 4s`.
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

// ---------------------------------------------------------------------------
// Footers / analytics
// ---------------------------------------------------------------------------

/// The per-turn completion footer:
/// `  ✻ Brewed for 12.4s · done 03:04 PM · ↑ 1,204 tok ↓ 356 tok ≈ $0.0004`
pub fn print_turn_footer(elapsed: Duration, prompt_tokens: u32, completion_tokens: u32, cost: f64) {
    let done = chrono::Local::now().format("%I:%M %p");
    let line = format!(
        "  ✻ Brewed for {:.1}s · done {} · ↑ {} tok ↓ {} tok ≈ ${:.4}",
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
        row(out, "total tokens", human_count(prompt_tokens + completion_tokens));
        row(out, "est. cost", format!("${cost:.4}"));
        row(out, "wall time", format!("{:.1}s", elapsed.as_secs_f64()));
        let _ = writeln!(out, "{}", accent_bold("╰─"));
    });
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
        assert_eq!(palette().name, "Neon Amber");
        assert!(set_theme("does-not-exist").is_none());
        assert!(set_theme(DEFAULT_THEME).is_some());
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
    fn spinner_message_pairs_verb_with_elapsed() {
        // Colour is suppressed in tests, so the message is plain text.
        assert_eq!(
            spinner_message("Brewing", Duration::from_secs(4)),
            "Brewing... · Thought for 4s"
        );
    }
}
