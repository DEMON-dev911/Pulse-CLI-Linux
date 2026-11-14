//! # Pulse — visual inspection tooling
//!
//! Drives a headless Chrome/Chromium/Edge/Brave instance to screenshot a page
//! and dump its rendered DOM, then analyses the result in-process: layout
//! overflow, accessibility gaps, WCAG colour contrast, asset counts and console
//! errors. The feedback is fed straight back into the model's context so Pulse
//! can self-heal broken layouts with `edit_file`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{
    clamp_output, optional_usize, required_str, resolve_path, ToolContext, ToolOutcome,
    MAX_TOOL_OUTPUT,
};
use crate::ui;

/// Default capture width when the caller does not specify one.
const DEFAULT_WIDTH: u32 = 1440;
/// Default capture height when the caller does not specify one.
const DEFAULT_HEIGHT: u32 = 900;
/// Minimum contrast ratio that satisfies WCAG AA for normal body text.
const WCAG_AA_RATIO: f64 = 4.5;

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Capture and analyse the rendered UI of a URL or local HTML file.
///
/// Resolves the target, screenshots it with a headless browser, extracts
/// geometry/accessibility/contrast metrics from the rendered DOM, and returns a
/// structured report. Never hard-fails the agent loop: missing browsers or
/// targets surface as [`ToolOutcome::failure`].
pub fn inspect_ui(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let target_raw = required_str(args, "target_url_or_file")?;
    let width = optional_usize(args, "width")
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(64, 8192);
    let height = optional_usize(args, "height")
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_HEIGHT)
        .clamp(64, 8192);

    // ---- Resolve the target -------------------------------------------------
    let is_url = target_raw.starts_with("http://") || target_raw.starts_with("https://");
    let (url, target_label) = if is_url {
        (target_raw.clone(), target_raw.clone())
    } else {
        let resolved = match resolve_path(ctx, &target_raw) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolOutcome::failure(
                    format!("invalid target · {target_raw}"),
                    format!("Error: {e:#}"),
                ));
            }
        };
        let resolved = if resolved.is_dir() {
            resolved.join("index.html")
        } else {
            resolved
        };
        if !resolved.exists() {
            return Ok(ToolOutcome::failure(
                format!("not found · {target_raw}"),
                format!(
                    "Target `{target_raw}` does not exist (looked at `{}`).\n\
                     Provide an existing HTML file, a directory containing index.html, \
                     or an http(s) URL.",
                    resolved.display()
                ),
            ));
        }
        (
            file_url(&resolved),
            ui::rel_path(&ctx.project_root, &resolved),
        )
    };

    if !ctx.quiet {
        ui::emit_tool_header(
            "inspect",
            &serde_json::json!({ "target": &target_label, "size": format!("{width}x{height}") }),
        );
    }

    // ---- Locate a browser ---------------------------------------------------
    let browser = match find_browser() {
        Some(path) => path,
        None => {
            return Ok(ToolOutcome::failure(
                "no browser found",
                "Could not locate a Chrome/Chromium/Edge/Brave executable.\n\
                 Set `PULSE_CHROME` to the browser binary path (e.g. \
                 `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`), \
                 or install Google Chrome.\n\
                 Searched: $PULSE_CHROME, $CHROME_PATH, standard macOS app bundles, \
                 and google-chrome/google-chrome-stable/chromium/chromium-browser/\
                 microsoft-edge/brave-browser on $PATH."
                    .to_string(),
            ));
        }
    };

    // ---- Prepare the snapshot directory ------------------------------------
    let snapshot_dir = ctx.project_root.join(".pulse").join("snapshots");
    fs::create_dir_all(&snapshot_dir)
        .with_context(|| format!("failed to create `{}`", snapshot_dir.display()))?;

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let screenshot = snapshot_dir.join(format!("{}-{stamp}.png", sanitize_filename(&target_label)));
    let timeout = Duration::from_secs(ctx.default_timeout.max(5));

    // ---- Pass 1: screenshot ------------------------------------------------
    let mut shot_cmd = Command::new(&browser);
    shot_cmd
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--hide-scrollbars")
        .arg("--virtual-time-budget=4000")
        .arg(format!("--window-size={width},{height}"))
        .arg(format!("--screenshot={}", screenshot.display()))
        .arg("--enable-logging=stderr")
        .arg("--v=0")
        .arg(&url);
    let shot = run_with_timeout(shot_cmd, timeout)?;

    // ---- Pass 2: dump the rendered DOM -------------------------------------
    let mut dom_cmd = Command::new(&browser);
    dom_cmd
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--virtual-time-budget=4000")
        .arg(format!("--window-size={width},{height}"))
        .arg("--dump-dom")
        .arg("--enable-logging=stderr")
        .arg("--v=0")
        .arg(&url);
    let dom_run = run_with_timeout(dom_cmd, timeout)?;

    let dom = if dom_run.stdout.trim().is_empty() {
        &shot.stdout
    } else {
        &dom_run.stdout
    };

    // ---- Console errors -----------------------------------------------------
    let mut console = scrape_console_errors(&shot.stderr);
    for line in scrape_console_errors(&dom_run.stderr) {
        if console.len() >= 20 {
            break;
        }
        if !console.contains(&line) {
            console.push(line);
        }
    }

    // ---- Analyse ------------------------------------------------------------
    let report = analyze_dom(dom, width);
    let has_screenshot = screenshot.is_file();

    let issues = report.overflow.len()
        + report.missing_alt.len()
        + report.contrast.len()
        + report.fixed_position
        + console.len();

    let mut content = String::new();
    content.push_str(&format!(
        "// visual inspection: {target_label} ({width}x{height})\n"
    ));
    if let Some(title) = &report.title {
        content.push_str(&format!("title: {title}\n"));
    }
    if has_screenshot {
        let bytes = fs::metadata(&screenshot).map(|m| m.len()).unwrap_or(0);
        content.push_str(&format!(
            "screenshot: {} ({})\n",
            ui::rel_path(&ctx.project_root, &screenshot),
            ui::human_size(bytes as usize)
        ));
    } else {
        content.push_str("screenshot: (not produced — the browser wrote no file)\n");
    }

    if !report.overflow.is_empty() || report.fixed_position > 0 {
        content.push_str("\n[geometry]\n");
        content.push_str(&format!("viewport: {width}x{height}\n"));
        if !report.overflow.is_empty() {
            content.push_str(&format!(
                "possible horizontal overflow: {}\n",
                report.overflow.len()
            ));
            for snippet in report.overflow.iter().take(5) {
                content.push_str(&format!("  - {snippet}\n"));
            }
        }
        if report.fixed_position > 0 {
            content.push_str(&format!(
                "fixed-position elements: {}\n",
                report.fixed_position
            ));
        }
    }

    if !report.missing_alt.is_empty() {
        content.push_str("\n[accessibility]\n");
        content.push_str(&format!(
            "images missing alt: {}\n",
            report.missing_alt.len()
        ));
        for src in report.missing_alt.iter().take(10) {
            content.push_str(&format!("  - <img src=\"{src}\">\n"));
        }
    }

    if !report.contrast.is_empty() {
        content.push_str("\n[contrast]\n");
        content.push_str(&format!(
            "{} low-contrast pair(s) below WCAG AA (4.5:1)\n",
            report.contrast.len()
        ));
        for finding in &report.contrast {
            content.push_str(&format!(
                "  - {} on {} = {:.2}:1\n",
                finding.fg, finding.bg, finding.ratio
            ));
        }
    }

    if report.dom_bytes > 0 {
        content.push_str("\n[assets]\n");
        content.push_str(&format!(
            "scripts: {} · stylesheets: {} · dom bytes: {}\n",
            report.scripts, report.stylesheets, report.dom_bytes
        ));
    }

    if !console.is_empty() {
        content.push_str("\n[console]\n");
        for line in console.iter().take(20) {
            content.push_str(&format!("- {line}\n"));
        }
    }

    if issues == 0 {
        content.push_str("\n[verdict]\nno visual issues detected.\n");
    } else {
        content.push_str(&format!(
            "\n[verdict]\n{issues} issue(s) found — fix layout, then re-run inspect_ui to confirm.\n"
        ));
        content.push_str(
            "\n[action required]\n\
             Pulse: repair each issue above using edit_file — constrain overflowing widths / add \
             `overflow` handling, add the missing `alt` attributes, and raise colour contrast to \
             at least 4.5:1 — then call `inspect_ui` again to verify the fix.\n",
        );
    }

    let content = clamp_output(&content, MAX_TOOL_OUTPUT);
    let screenshot_count = usize::from(has_screenshot);
    let summary = if issues == 0 {
        format!("clean · {screenshot_count} screenshot")
    } else {
        format!(
            "{issues} issue{} · {screenshot_count} screenshot",
            if issues == 1 { "" } else { "s" }
        )
    };

    Ok(ToolOutcome::success(summary, content))
}

// ---------------------------------------------------------------------------
// Browser discovery
// ---------------------------------------------------------------------------

/// Locate a usable headless-capable browser executable.
///
/// Honours `$PULSE_CHROME` / `$CHROME_PATH` first, then probes the standard
/// install locations for the current platform, then falls back to `$PATH`.
fn find_browser() -> Option<PathBuf> {
    for var in ["PULSE_CHROME", "CHROME_PATH"] {
        if let Ok(value) = std::env::var(var) {
            let value = value.trim();
            if !value.is_empty() {
                let candidate = PathBuf::from(value);
                if browser_works(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    if cfg!(target_os = "macos") {
        const MAC_CANDIDATES: [&str; 4] = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        for candidate in MAC_CANDIDATES {
            let candidate = PathBuf::from(candidate);
            if browser_works(&candidate) {
                return Some(candidate);
            }
        }
    }

    let path_names: &[&str] = if cfg!(windows) {
        &["chrome.exe", "msedge.exe"]
    } else {
        &[
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "brave-browser",
        ]
    };
    for name in path_names {
        if let Some(candidate) = which(name) {
            if browser_works(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Confirm a candidate path is an executable browser that responds to `--version`.
fn browser_works(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    run_with_timeout(cmd, Duration::from_secs(5))
        .map(|out| !out.timed_out)
        .unwrap_or(false)
}

/// Resolve an executable name against `$PATH` (a tiny `which`).
fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Process execution
// ---------------------------------------------------------------------------

/// Captured output of a bounded subprocess run.
struct RunOutput {
    stdout: String,
    stderr: String,
    timed_out: bool,
}

/// Spawn `cmd` with piped stdio, draining both streams on helper threads and
/// killing the child if it outlives `timeout`.
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<RunOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("failed to spawn the browser process")?;

    let stdout = child
        .stdout
        .take()
        .context("browser stdout pipe was unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("browser stderr pipe was unavailable")?;
    let stdout_handle = std::thread::spawn(move || read_to_string_lossy(stdout));
    let stderr_handle = std::thread::spawn(move || read_to_string_lossy(stderr));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let _exit = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("failed while waiting for the browser process"),
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(RunOutput {
        stdout,
        stderr,
        timed_out,
    })
}

/// Read an entire stream into a `String`, lossily decoding invalid UTF-8.
fn read_to_string_lossy<R: Read>(mut reader: R) -> String {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

// ---------------------------------------------------------------------------
// DOM analysis
// ---------------------------------------------------------------------------

/// Aggregated findings extracted from a rendered DOM dump.
struct DomReport {
    title: Option<String>,
    missing_alt: Vec<String>,
    overflow: Vec<String>,
    fixed_position: usize,
    contrast: Vec<ContrastFinding>,
    scripts: usize,
    stylesheets: usize,
    dom_bytes: usize,
}

/// A single low-contrast foreground/background pair.
struct ContrastFinding {
    fg: String,
    bg: String,
    ratio: f64,
}

/// A parsed opening tag: its lowercased name, raw attribute text and full text.
struct Tag<'a> {
    name: String,
    attrs: &'a str,
    raw: &'a str,
}

/// Run the full set of DOM analyses over `dom` at the given viewport width.
fn analyze_dom(dom: &str, viewport_width: u32) -> DomReport {
    let tags = scan_all_tags(dom);
    let stylesheets = tags
        .iter()
        .filter(|t| {
            t.name == "link"
                && attr_value(t.attrs, "rel")
                    .map_or(false, |r| r.eq_ignore_ascii_case("stylesheet"))
        })
        .count();
    let scripts = tags.iter().filter(|t| t.name == "script").count();

    DomReport {
        title: extract_title(dom),
        missing_alt: find_images_missing_alt(dom),
        overflow: find_overflowing_elements(dom, viewport_width),
        fixed_position: count_fixed_position(dom),
        contrast: find_contrast_failures(dom),
        scripts,
        stylesheets,
        dom_bytes: dom.len(),
    }
}

/// Parse every opening tag in `dom`, skipping closing/comment/doctype markers.
fn scan_all_tags(dom: &str) -> Vec<Tag<'_>> {
    let bytes = dom.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'/' | b'!' | b'?') {
            i += 1;
            continue;
        }
        let name_start = j;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'-' | b'_' | b':'))
        {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        let name = dom[name_start..j].to_ascii_lowercase();
        match find_tag_end(dom, j) {
            Some(end) => {
                out.push(Tag {
                    name,
                    attrs: &dom[j..end],
                    raw: &dom[i..=end],
                });
                i = end + 1;
            }
            None => break,
        }
    }
    out
}

/// Find the index of the `>` closing a tag, ignoring `>` inside quoted values.
fn find_tag_end(dom: &str, from: usize) -> Option<usize> {
    let bytes = dom.as_bytes();
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'"' || c == b'\'' {
                    quote = Some(c);
                } else if c == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Extract the value of `attr` from a raw attribute string, case-insensitively.
fn attr_value(attrs: &str, attr: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let obytes = attrs.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(attr) {
        let abs = from + pos;
        let before_ok = abs == 0 || !is_attr_char(lbytes[abs - 1]);
        let mut j = abs + attr.len();
        while j < lbytes.len() && lbytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if before_ok && j < lbytes.len() && lbytes[j] == b'=' {
            let mut k = j + 1;
            while k < obytes.len() && obytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < obytes.len() && (obytes[k] == b'"' || obytes[k] == b'\'') {
                let quote = obytes[k];
                let value_from = k + 1;
                if let Some(end) = attrs[value_from..].find(quote as char) {
                    return Some(attrs[value_from..value_from + end].to_string());
                }
                return None;
            }
            let mut e = k;
            while e < obytes.len()
                && !matches!(obytes[e], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
            {
                e += 1;
            }
            if e > k {
                return Some(attrs[k..e].to_string());
            }
            return None;
        }
        from = abs + attr.len();
    }
    None
}

/// Whether a byte may appear inside an attribute / property name.
fn is_attr_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':')
}

/// Extract the document `<title>` text, if any.
fn extract_title(dom: &str) -> Option<String> {
    let lower = dom.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after = start + "<title".len();
    let open_end = dom[after..].find('>')? + after;
    let rest = &dom[open_end + 1..];
    let close = rest.to_ascii_lowercase().find("</title")?;
    let title = decode_entities(rest[..close].trim());
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// Decode the handful of entities that commonly appear in document titles.
fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// Collect the `src` of every `<img>` that lacks an `alt` attribute.
fn find_images_missing_alt(dom: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tag in scan_all_tags(dom) {
        if tag.name != "img" {
            continue;
        }
        if attr_value(tag.attrs, "alt").is_none() {
            out.push(attr_value(tag.attrs, "src").unwrap_or_else(|| "(no src)".to_string()));
        }
    }
    out
}

/// Flag inline-styled elements whose `px` width or height exceeds the viewport.
fn find_overflowing_elements(dom: &str, viewport_width: u32) -> Vec<String> {
    let mut out = Vec::new();
    for tag in scan_all_tags(dom) {
        let style = match attr_value(tag.attrs, "style") {
            Some(s) => s,
            None => continue,
        };
        if !style.to_ascii_lowercase().contains("overflow") {
            continue;
        }
        let overflow = px_value(&style, "width").map_or(false, |w| w > viewport_width)
            || px_value(&style, "height").map_or(false, |h| h > viewport_width);
        if overflow {
            out.push(truncate(tag.raw, 120));
            if out.len() >= 5 {
                break;
            }
        }
    }
    out
}

/// Read a `prop: <digits>px` declaration from an inline style string.
fn px_value(style: &str, prop: &str) -> Option<u32> {
    let lower = style.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(prop) {
        let abs = from + pos;
        let before_ok = abs == 0 || !is_attr_char(bytes[abs - 1]);
        let mut j = abs + prop.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if before_ok && j < bytes.len() && bytes[j] == b':' {
            let mut k = j + 1;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            let mut e = k;
            while e < bytes.len() && bytes[e].is_ascii_digit() {
                e += 1;
            }
            if e > k && lower[e..].starts_with("px") {
                return style[k..e].parse::<u32>().ok();
            }
            return None;
        }
        from = abs + prop.len();
    }
    None
}

/// Count elements carrying an inline `position: fixed` declaration.
fn count_fixed_position(dom: &str) -> usize {
    scan_all_tags(dom)
        .iter()
        .filter(|tag| {
            attr_value(tag.attrs, "style").map_or(false, |style| {
                let lower = style.to_ascii_lowercase();
                lower.contains("position:fixed") || lower.contains("position: fixed")
            })
        })
        .count()
}

/// Find inline colour/background hex pairs that fail WCAG AA contrast.
fn find_contrast_failures(dom: &str) -> Vec<ContrastFinding> {
    let mut out = Vec::new();
    for tag in scan_all_tags(dom) {
        let style = match attr_value(tag.attrs, "style") {
            Some(s) => s,
            None => continue,
        };
        let fg_hex = match style_color(&style, "color") {
            Some(h) => h,
            None => continue,
        };
        let bg_hex = match style_color(&style, "background-color")
            .or_else(|| style_color(&style, "background"))
        {
            Some(h) => h,
            None => continue,
        };
        let fg = match parse_hex_color(&fg_hex) {
            Some(c) => c,
            None => continue,
        };
        let bg = match parse_hex_color(&bg_hex) {
            Some(c) => c,
            None => continue,
        };
        let ratio = contrast_ratio(fg, bg);
        if ratio < WCAG_AA_RATIO {
            out.push(ContrastFinding {
                fg: normalize_hex(fg),
                bg: normalize_hex(bg),
                ratio,
            });
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

/// Read a `prop: #hex` declaration from an inline style string.
fn style_color(style: &str, prop: &str) -> Option<String> {
    let lower = style.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let obytes = style.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(prop) {
        let abs = from + pos;
        let before_ok = abs == 0 || !is_attr_char(bytes[abs - 1]);
        let mut j = abs + prop.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if before_ok && j < bytes.len() && bytes[j] == b':' {
            let mut k = j + 1;
            while k < obytes.len() && obytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < obytes.len() && obytes[k] == b'#' {
                let mut e = k + 1;
                while e < obytes.len() && obytes[e].is_ascii_hexdigit() {
                    e += 1;
                }
                if e > k + 1 {
                    return Some(style[k..e].to_string());
                }
            }
            return None;
        }
        from = abs + prop.len();
    }
    None
}

// ---------------------------------------------------------------------------
// Colour maths
// ---------------------------------------------------------------------------

/// Parse `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` into an RGB triple.
fn parse_hex_color(raw: &str) -> Option<(u8, u8, u8)> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed).trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let short = |i: usize| {
        u8::from_str_radix(&digits[i..i + 1], 16)
            .ok()
            .map(|v: u8| v * 17)
    };
    let long = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
    match digits.len() {
        3 | 4 => Some((short(0)?, short(1)?, short(2)?)),
        6 | 8 => Some((long(0)?, long(2)?, long(4)?)),
        _ => None,
    }
}

/// Format an RGB triple as a lowercase `#rrggbb` string.
fn normalize_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

/// WCAG 2.x relative luminance of an sRGB colour.
fn relative_luminance(rgb: (u8, u8, u8)) -> f64 {
    fn channel(value: u8) -> f64 {
        let value = f64::from(value) / 255.0;
        if value <= 0.03928 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(rgb.0) + 0.7152 * channel(rgb.1) + 0.0722 * channel(rgb.2)
}

/// WCAG contrast ratio between two colours (1.0 … 21.0).
fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

// ---------------------------------------------------------------------------
// Console scraping
// ---------------------------------------------------------------------------

/// Extract unique `CONSOLE` / `ERROR:` lines from browser stderr (max 20).
fn scrape_console_errors(stderr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in stderr.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("console") || lower.contains("error:")) {
            continue;
        }
        let cleaned = clean_log_line(line);
        if cleaned.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing == &cleaned) {
            out.push(cleaned);
        }
        if out.len() >= 20 {
            break;
        }
    }
    out
}

/// Strip leading bracketed log prefixes and surrounding quotes from a line.
fn clean_log_line(line: &str) -> String {
    let mut rest = line.trim();
    while rest.starts_with('[') {
        match rest.find(']') {
            Some(end) => rest = rest[end + 1..].trim_start(),
            None => break,
        }
    }
    truncate(rest.trim().trim_matches('"').trim(), 240)
}

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

/// Turn a target (URL or path) into a filesystem-safe lowercase slug.
fn sanitize_filename(target: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in target.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    let limited: String = trimmed.chars().take(60).collect();
    let limited = limited.trim_end_matches('-').to_string();
    if limited.is_empty() {
        "target".to_string()
    } else {
        limited
    }
}

/// Build a percent-encoded `file://` URL from a local path.
fn file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 8);
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                encoded.push(byte as char);
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Truncate a single-line snippet to `max` characters.
fn truncate(text: &str, max: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flattened.chars().count() <= max {
        flattened
    } else {
        flattened.chars().take(max).collect::<String>() + "…"
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing_and_contrast_ratio() {
        assert_eq!(parse_hex_color("#000000"), Some((0, 0, 0)));
        assert_eq!(parse_hex_color("#fff"), Some((255, 255, 255)));
        assert_eq!(parse_hex_color("#FFFFFF"), Some((255, 255, 255)));
        assert_eq!(parse_hex_color("#9aa0a6ff"), Some((0x9a, 0xa0, 0xa6)));
        assert_eq!(parse_hex_color("not-a-colour"), None);

        let white_on_black = contrast_ratio((255, 255, 255), (0, 0, 0));
        assert!(
            (white_on_black - 21.0).abs() < 0.01,
            "white-on-black should be 21.0, got {white_on_black}"
        );

        let identical = contrast_ratio((18, 52, 86), (18, 52, 86));
        assert!(
            (identical - 1.0).abs() < 1.0e-9,
            "identical colours should be 1.0, got {identical}"
        );
    }

    #[test]
    fn filename_sanitiser_produces_safe_slugs() {
        let slug = sanitize_filename("http://localhost:3000/My Page.HTML?x=1");
        assert!(!slug.is_empty());
        assert!(
            slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "slug contained unsafe characters: {slug}"
        );
        assert!(!slug.starts_with('-') && !slug.ends_with('-'));
        assert_eq!(sanitize_filename("!!!"), "target");
    }

    #[test]
    fn scanner_finds_images_missing_alt() {
        let dom = r#"<html><body>
            <img src="hero.png">
            <img src="logo.svg" alt="Logo">
            <img class="x" src="photo.jpg" alt="">
            </body></html>"#;
        let missing = find_images_missing_alt(dom);
        assert_eq!(missing.len(), 1, "unexpected missing-alt set: {missing:?}");
        assert_eq!(missing[0], "hero.png");
    }

    #[test]
    fn scanner_flags_low_contrast_pairs() {
        let dom = r#"<p style="color: #9aa0a6; background-color: #ffffff">faint</p>"#;
        let findings = find_contrast_failures(dom);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].fg, "#9aa0a6");
        assert_eq!(findings[0].bg, "#ffffff");
        assert!(findings[0].ratio < WCAG_AA_RATIO);
    }
}
