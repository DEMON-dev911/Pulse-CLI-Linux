//! # Pulse — tool registration, schema generation and routing
//!
//! Routes model-issued tool calls to concrete implementations, enforces path
//! sandboxing, and gates sensitive operations behind a confirmation prompt
//! whose aggressiveness is set by [`Permission`].

pub mod fs;
pub mod shell;
pub mod visual;

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::api::ToolDefinition;

/// How aggressively Pulse confirms before acting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// Confirm every file mutation and every shell command.
    Strict,
    /// Auto-approve reads, edits and safe commands; confirm destructive ones.
    Balanced,
    /// Never prompt — fully autonomous auto-pilot (`--vibe`).
    FullVibe,
}

impl Default for Permission {
    fn default() -> Self {
        Permission::Balanced
    }
}

impl Permission {
    /// Stable, lowercase identifier used by `/permissions`.
    pub fn id(&self) -> &'static str {
        match self {
            Permission::Strict => "strict",
            Permission::Balanced => "balanced",
            Permission::FullVibe => "full-vibe",
        }
    }

    /// Human-readable description used by `/permissions`.
    pub fn describe(&self) -> &'static str {
        match self {
            Permission::Strict => "confirm every edit and every shell command",
            Permission::Balanced => "auto-approve edits, confirm destructive commands",
            Permission::FullVibe => "autonomous — never prompts",
        }
    }

    /// Parse a mode name (`strict` | `balanced` | `full-vibe` | `vibe`).
    pub fn from_name(name: &str) -> Option<Permission> {
        match name.trim().to_ascii_lowercase().as_str() {
            "strict" | "ask" => Some(Permission::Strict),
            "balanced" | "normal" => Some(Permission::Balanced),
            "full-vibe" | "fullvibe" | "vibe" | "auto" => Some(Permission::FullVibe),
            _ => None,
        }
    }

    /// Advance to the next mode, wrapping around.
    pub fn cycle(self) -> Permission {
        match self {
            Permission::Strict => Permission::Balanced,
            Permission::Balanced => Permission::FullVibe,
            Permission::FullVibe => Permission::Strict,
        }
    }
}

/// A reversible record of a file mutation, used by `/undo` and `/rewind`.
#[derive(Debug, Clone)]
pub enum Snapshot {
    /// The file did not exist before; undo deletes it.
    Created(PathBuf),
    /// The file existed; undo restores the previous bytes.
    Modified { path: PathBuf, previous: Vec<u8> },
}

impl Snapshot {
    /// The file this snapshot refers to.
    pub fn path(&self) -> &Path {
        match self {
            Snapshot::Created(p) => p,
            Snapshot::Modified { path, .. } => path,
        }
    }

    /// Whether this snapshot recorded the creation of a new file.
    pub fn is_creation(&self) -> bool {
        matches!(self, Snapshot::Created(_))
    }
}

/// Ambient state shared by every tool invocation.
pub struct ToolContext {
    pub project_root: PathBuf,
    /// Additional directories mounted via `/add-dir`.
    pub extra_roots: Vec<PathBuf>,
    /// Confirmation aggressiveness.
    pub mode: Permission,
    /// Default subprocess timeout in seconds.
    pub default_timeout: u64,
    /// Maximum bytes a single `read_file` call may return.
    pub max_read_bytes: usize,
    /// LIFO stack of file mutations for `/undo`.
    pub snapshots: Vec<Snapshot>,
}

impl ToolContext {
    pub fn new(project_root: PathBuf, mode: Permission, default_timeout: u64) -> Self {
        Self {
            project_root,
            extra_roots: Vec::new(),
            mode,
            default_timeout,
            max_read_bytes: crate::config::DEFAULT_MAX_READ_BYTES,
            snapshots: Vec::new(),
        }
    }

    /// Full-vibe auto-pilot: no prompts at all.
    pub fn auto_accept(&self) -> bool {
        self.mode == Permission::FullVibe
    }

    /// Whether file mutations require confirmation.
    pub fn gates_edits(&self) -> bool {
        self.mode == Permission::Strict
    }

    /// Whether shell commands require confirmation.
    pub fn gates_shell(&self) -> bool {
        self.mode != Permission::FullVibe
    }

    /// Set the active permission mode.
    pub fn set_mode(&mut self, mode: Permission) {
        self.mode = mode;
    }

    /// Mount an external directory into the workspace sandbox.
    pub fn add_root(&mut self, root: PathBuf) -> bool {
        let root = crate::config::normalize_path(&root);
        if self.extra_roots.contains(&root) {
            return false;
        }
        self.extra_roots.push(root);
        true
    }

    /// Every directory a tool may touch.
    pub fn roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.project_root.clone()];
        roots.extend(self.extra_roots.iter().cloned());
        roots
    }

    /// A lightweight copy sharing the filesystem view but with an empty snapshot
    /// stack, for running independent read-only tools concurrently.
    pub fn read_view(&self) -> ToolContext {
        ToolContext {
            project_root: self.project_root.clone(),
            extra_roots: self.extra_roots.clone(),
            mode: self.mode,
            default_timeout: self.default_timeout,
            max_read_bytes: self.max_read_bytes,
            snapshots: Vec::new(),
        }
    }

    /// Record a pre-mutation snapshot.
    pub fn push_snapshot_modified(&mut self, path: PathBuf, previous: Vec<u8>) {
        self.snapshots.push(Snapshot::Modified { path, previous });
    }

    pub fn push_snapshot_created(&mut self, path: PathBuf) {
        self.snapshots.push(Snapshot::Created(path));
    }
}

/// The result of a tool invocation.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    /// Whether the tool succeeded.
    pub ok: bool,
    /// One-line human-readable result shown in the card footer.
    pub summary: String,
    /// Full payload returned to the model.
    pub content: String,
}

impl ToolOutcome {
    pub fn success(summary: impl Into<String>, content: impl Into<String>) -> Self {
        Self { ok: true, summary: summary.into(), content: content.into() }
    }

    pub fn failure(summary: impl Into<String>, content: impl Into<String>) -> Self {
        Self { ok: false, summary: summary.into(), content: content.into() }
    }
}

/// Maximum characters returned to the model from any single tool call.
pub const MAX_TOOL_OUTPUT: usize = 40_000;

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Execute a native tool by name. Never panics: all failures become
/// [`ToolOutcome::failure`].
pub async fn dispatch(name: &str, args: Value, ctx: &mut ToolContext) -> ToolOutcome {
    let result: Result<ToolOutcome> = match name {
        "read_file" => fs::read_file(&args, ctx),
        "write_file" => fs::write_file(&args, ctx),
        "edit_file" => fs::edit_file(&args, ctx),
        "delete_file" => fs::delete_file(&args, ctx),
        "list_dir" => fs::list_dir(&args, ctx),
        "file_search" => fs::file_search(&args, ctx),
        "grep_search" => fs::grep_search(&args, ctx),
        "run_command" => shell::run_command(&args, ctx).await,
        "view_git_diff" => shell::view_git_diff(&args, ctx).await,
        "inspect_ui" => visual::inspect_ui(&args, ctx),
        other => Err(anyhow::anyhow!("unknown tool `{other}`")),
    };

    match result {
        Ok(outcome) => outcome,
        Err(e) => ToolOutcome::failure("failed", format!("Error: {e:#}")),
    }
}

/// Whether `name` is a native, side-effect-free tool whose work is pure
/// blocking filesystem IO.
///
/// Such tools are safe to fan out concurrently on the blocking pool, unlike
/// mutations (`write_file`/`edit_file`/`delete_file`), shell commands (which
/// prompt for confirmation) or MCP calls (which share one server handle).
pub fn is_read_only(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "list_dir" | "file_search" | "grep_search" | "inspect_ui"
    )
}

/// Execute a synchronous, read-only native tool. Returns `None` for anything
/// that must go through the async [`dispatch`] path.
///
/// These tools never await, so the agent runs several of them at once on the
/// blocking pool rather than serialising them on the single-threaded runtime.
pub fn dispatch_read(name: &str, args: Value, ctx: &mut ToolContext) -> Option<ToolOutcome> {
    let result: Result<ToolOutcome> = match name {
        "read_file" => fs::read_file(&args, ctx),
        "list_dir" => fs::list_dir(&args, ctx),
        "file_search" => fs::file_search(&args, ctx),
        "grep_search" => fs::grep_search(&args, ctx),
        "inspect_ui" => visual::inspect_ui(&args, ctx),
        _ => return None,
    };
    Some(match result {
        Ok(outcome) => outcome,
        Err(e) => ToolOutcome::failure("failed", format!("Error: {e:#}")),
    })
}

/// The native tool catalogue advertised to the model.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new(
            "read_file",
            "Read a UTF-8 text file from disk. Only the first 200 lines are returned by default; \
             use offset_line/limit_lines to window larger files. Binary files are rejected \
             automatically to protect the context window.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the project root." },
                    "offset_line": { "type": "integer", "description": "1-based first line to read (default 1)." },
                    "limit_lines": { "type": "integer", "description": "Maximum number of lines to return (default 200)." }
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::new(
            "write_file",
            "Create or fully overwrite a file using an atomic temp-file-then-rename write. \
             Missing parent directories are created. Prefer edit_file for surgical changes.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the project root." },
                    "content": { "type": "string", "description": "Complete file contents." }
                },
                "required": ["path", "content"]
            }),
        ),
        ToolDefinition::new(
            "edit_file",
            "Exact search-and-replace within an existing file, preserving surrounding whitespace. \
             `target_str` must match byte-for-byte and be unique unless `replace_all` is true.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the project root." },
                    "target_str": { "type": "string", "description": "Exact existing text to replace." },
                    "replacement_str": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)." }
                },
                "required": ["path", "target_str", "replacement_str"]
            }),
        ),
        ToolDefinition::new(
            "delete_file",
            "Delete a file. Requires interactive confirmation unless auto-pilot mode is enabled.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the project root." }
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::new(
            "list_dir",
            "Recursively list a directory tree, respecting .gitignore (via the `ignore` crate).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory relative to the project root (default '.')." },
                    "depth": { "type": "integer", "description": "Maximum recursion depth (default 3)." }
                },
                "required": []
            }),
        ),
        ToolDefinition::new(
            "file_search",
            "Locate files by glob pattern (e.g. `**/*.rs`, `src/**/mod.ts`). Fast and gitignore-aware.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern to match against file paths." },
                    "path": { "type": "string", "description": "Directory to search under (default '.')." }
                },
                "required": ["pattern"]
            }),
        ),
        ToolDefinition::new(
            "grep_search",
            "Regex search across file contents, returning `path:line: text` matches.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Rust regex pattern." },
                    "path": { "type": "string", "description": "Directory to search under (default '.')." },
                    "case_insensitive": { "type": "boolean", "description": "Case-insensitive matching (default false)." }
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::new(
            "run_command",
            "Run a shell command in the project root and stream its output. Use this to build, test, \
             lint or inspect the repository. Output is capped at ~100 lines per stream; pass \
             full_output=true only when you genuinely need the entire log.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command (executed via `sh -c`)." },
                    "timeout_secs": { "type": "integer", "description": "Hard timeout in seconds (default 120)." },
                    "full_output": { "type": "boolean", "description": "Return the full, untruncated stdout/stderr (default false)." }
                },
                "required": ["command"]
            }),
        ),
        ToolDefinition::new(
            "view_git_diff",
            "Summarise the working tree: staged/unstaged status plus a diff stat against HEAD.",
            json!({ "type": "object", "properties": {}, "required": [] }),
        ),
        ToolDefinition::new(
            "inspect_ui",
            "Render a page in headless Chrome/Chromium and analyse the result: screenshots it to \
             `.pulse/snapshots/` and reports horizontal overflow, images missing `alt`, WCAG colour \
             contrast failures, fixed-position elements and console errors. Call this after any \
             HTML/CSS change and iterate until the report is clean.",
            json!({
                "type": "object",
                "properties": {
                    "target_url_or_file": { "type": "string", "description": "An http(s) URL, or a local .html file / directory relative to the project root." },
                    "width": { "type": "integer", "description": "Viewport width in px (default 1440)." },
                    "height": { "type": "integer", "description": "Viewport height in px (default 900)." }
                },
                "required": ["target_url_or_file"]
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------
// Path sandboxing
// ---------------------------------------------------------------------------

fn home_dir() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
}

fn expand_tilde(raw: &str) -> String {
    if raw == "~" {
        return home_dir().unwrap_or_else(|| raw.to_string());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return format!("{home}/{rest}");
        }
    }
    raw.to_string()
}

/// Lexically normalise a path without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a model-supplied path inside the workspace sandbox.
///
/// Rejects any path that escapes the project root (or a directory mounted with
/// `/add-dir`), e.g. `../../etc/passwd`.
pub fn resolve_path(ctx: &ToolContext, raw: &str) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        bail!("empty path");
    }
    let expanded = expand_tilde(raw);
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        ctx.project_root.join(candidate)
    };
    let normalized = normalize(&joined);

    for root in ctx.roots() {
        let root = normalize(&root);
        if normalized.starts_with(&root) {
            return Ok(normalized);
        }
    }

    bail!(
        "path `{raw}` escapes the workspace sandbox ({})",
        ctx.project_root.display()
    );
}

// ---------------------------------------------------------------------------
// Guardrails
// ---------------------------------------------------------------------------

/// Heuristic detection of destructive shell commands.
pub fn is_destructive(command: &str) -> bool {
    let lowered = command.to_lowercase();
    const PATTERNS: &[&str] = &[
        "rm -rf",
        "rm -fr",
        "rm -r ",
        "rm -f ",
        "sudo ",
        "mkfs",
        "dd if=",
        ":(){",
        "git reset --hard",
        "git clean -",
        "git push --force",
        "git push -f",
        "git checkout .",
        "git branch -d",
        "git branch -D",
        "drop table",
        "drop database",
        "truncate table",
        "shutdown",
        "reboot",
        "chmod -r 777",
        "> /dev/sda",
        "curl | sh",
        "curl | bash",
        "wget | sh",
        "wget | bash",
    ];
    PATTERNS.iter().any(|p| lowered.contains(&p.to_lowercase()))
}

/// Ask the user to approve a sensitive action.
///
/// Returns `true` when the action should proceed. Selecting
/// *Always allow this session* flips the context into [`Permission::FullVibe`].
pub fn confirm(prompt: &str, ctx: &mut ToolContext) -> Result<bool> {
    if ctx.auto_accept() {
        return Ok(true);
    }

    let theme = dialoguer::theme::ColorfulTheme::default();
    let items = ["Yes, run it", "No, skip this", "Always allow for this session"];
    let selection = dialoguer::Select::with_theme(&theme)
        .with_prompt(prompt)
        .items(&items)
        .default(0)
        .interact();

    match selection {
        Ok(0) => Ok(true),
        Ok(1) => Ok(false),
        Ok(_) => {
            ctx.set_mode(Permission::FullVibe);
            Ok(true)
        }
        // Non-interactive stdin: fail closed.
        Err(_) => Ok(false),
    }
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

pub fn required_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("missing required string parameter `{key}`"))
}

pub fn optional_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn optional_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

pub fn optional_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// Cap a payload before it is handed back to the model.
pub fn clamp_output(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n… [output truncated to {max} characters]")
}

/// Cap a payload by *line count*, keeping the head and tail.
///
/// Used to stop a noisy build or test run from serialising thousands of lines
/// of context. `max_lines` counts the lines retained (head + tail); a marker
/// stands in for whatever was elided.
pub fn clamp_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.to_string();
    }
    let head = (max_lines * 3 / 4).max(1);
    let tail = max_lines.saturating_sub(head);
    let mut out = String::new();
    for line in &lines[..head] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&format!("… [{} lines omitted] …\n", lines.len() - head - tail));
    for line in &lines[lines.len() - tail..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}
