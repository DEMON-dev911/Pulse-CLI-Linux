//! # Pulse — tool registration, schema generation and routing
//!
//! Routes model-issued tool calls to concrete implementations, enforces path
//! sandboxing, and gates sensitive operations behind a confirmation prompt
//! whose aggressiveness is set by [`Permission`].

pub mod fs;
pub mod shell;
pub mod visual;

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
    /// Simulate mutations without changing files or starting shell commands.
    pub dry_run: bool,
    /// Planning mode rejects writes and non-read-only shell commands.
    pub planning_mode: bool,
    /// Shared turn cancellation flag used by streaming and child processes.
    pub cancel: Arc<AtomicBool>,
    pub cancel_listener_active: Arc<AtomicBool>,
    pub cancel_input_pause: Arc<AtomicBool>,
    pub cancel_input_paused: Arc<AtomicBool>,
    /// Suppress tool decorations for print/JSON mode.
    pub quiet: bool,
    /// Number of diff preview cards already displayed in the current turn.
    pub diffs_shown_this_turn: usize,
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
            dry_run: false,
            planning_mode: false,
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_listener_active: Arc::new(AtomicBool::new(false)),
            cancel_input_pause: Arc::new(AtomicBool::new(false)),
            cancel_input_paused: Arc::new(AtomicBool::new(false)),
            quiet: false,
            diffs_shown_this_turn: 0,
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
            dry_run: self.dry_run,
            planning_mode: self.planning_mode,
            cancel: Arc::clone(&self.cancel),
            cancel_listener_active: Arc::clone(&self.cancel_listener_active),
            cancel_input_pause: Arc::clone(&self.cancel_input_pause),
            cancel_input_paused: Arc::clone(&self.cancel_input_paused),
            quiet: self.quiet,
            diffs_shown_this_turn: self.diffs_shown_this_turn,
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
        Self {
            ok: true,
            summary: summary.into(),
            content: content.into(),
        }
    }

    pub fn failure(summary: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            ok: false,
            summary: summary.into(),
            content: content.into(),
        }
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
    if ctx.planning_mode && matches!(name, "write_file" | "edit_file" | "delete_file") {
        return ToolOutcome::failure(
            "planning mode",
            "File mutations are blocked in Planning Mode.",
        );
    }
    if ctx.dry_run && name == "inspect_ui" {
        if ctx.quiet {
            eprintln!("dry run · UI inspection was not started for the requested target");
        } else {
            crate::ui::print_hint("dry run · UI inspection was not started");
        }
        return ToolOutcome::success(
            "dry run · inspect_ui",
            "Dry run: UI inspection was not started and no screenshot was written.",
        );
    }
    if ctx.dry_run && matches!(name, "save_user_memory" | "forget_user_memory") {
        return ToolOutcome::success(
            format!("dry run · {name}"),
            format!("Dry run: `{name}` was not applied."),
        );
    }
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
        "save_user_memory" => save_user_memory(&args),
        "forget_user_memory" => forget_user_memory(&args),
        other => Err(anyhow::anyhow!("unknown tool `{other}`")),
    };

    match result {
        Ok(outcome) => outcome,
        Err(e) => ToolOutcome::failure("failed", format!("Error: {e:#}")),
    }
}

fn save_user_memory(args: &Value) -> Result<ToolOutcome> {
    let category = required_str(args, "category")?;
    let key = required_str(args, "key")?;
    let value = required_str(args, "value")?;
    let result = crate::memory::MemoryStore::open()?.save_user_memory(&category, &key, &value)?;
    Ok(ToolOutcome::success("saved local user memory", result))
}

fn forget_user_memory(args: &Value) -> Result<ToolOutcome> {
    let query = required_str(args, "query")?;
    let result = crate::memory::MemoryStore::open()?.forget_user_memory(&query)?;
    Ok(ToolOutcome::success("updated local user memory", result))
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
        ToolDefinition::new(
            "save_user_memory",
            "Save an explicit, durable user preference or fact locally in ~/.pulse/memory. \
             Use only for information the user states about themselves or their preferences; \
             never save credentials, secrets, or inferred sensitive attributes. Keep facts concise.",
            json!({
                "type": "object",
                "properties": {
                    "category": { "type": "string", "enum": ["identity", "role_and_skill_level", "communication_style", "tech_preferences", "likes_and_dislikes", "fact"] },
                    "key": { "type": "string", "description": "Field name or concise fact label." },
                    "value": { "type": "string", "description": "Preference or durable fact stated by the user." }
                },
                "required": ["category", "key", "value"]
            }),
        ),
        ToolDefinition::new(
            "forget_user_memory",
            "Remove locally saved profile preferences or durable facts matching a query after \
             the user asks Pulse to forget or update them.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Name, preference, or fact text to remove." }
                },
                "required": ["query"]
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

/// Check if a shell command is a standard, safe project or inspection command
/// that can always be auto-approved in EDIT and AUTO modes.
pub fn is_safe_routine_command(command: &str) -> bool {
    let lower = command.trim().to_lowercase();

    // Sudo, format, or pipe-to-shell is never auto-approved
    if lower.contains("sudo ")
        || lower.starts_with("sudo")
        || lower.contains("| sh")
        || lower.contains("| bash")
        || lower.contains("| zsh")
        || lower.contains("|sh")
        || lower.contains("|bash")
    {
        return false;
    }

    const SAFE_PREFIXES: &[&str] = &[
        "node -v",
        "node --version",
        "npm -v",
        "npm --version",
        "bun -v",
        "bun --version",
        "pnpm -v",
        "pnpm --version",
        "yarn -v",
        "yarn --version",
        "cargo --version",
        "cargo -v",
        "rustc --version",
        "git status",
        "git diff",
        "git log",
        "git branch",
        "git show",
        "git rev-parse",
        "ls",
        "pwd",
        "which",
        "echo",
        "cat",
        "head",
        "tail",
        "wc",
        "npm install",
        "npm i",
        "npm run build",
        "npm run test",
        "npm test",
        "npm run lint",
        "npm run check",
        "npm run dev",
        "bun install",
        "bun i",
        "bun run build",
        "bun test",
        "bun run dev",
        "pnpm install",
        "pnpm i",
        "pnpm run build",
        "pnpm test",
        "yarn install",
        "yarn build",
        "yarn test",
        "cargo check",
        "cargo test",
        "cargo build",
        "cargo clippy",
        "cargo fmt",
        "cargo run",
    ];

    for prefix in SAFE_PREFIXES {
        if lower == *prefix || lower.starts_with(&format!("{prefix} ")) {
            return true;
        }
    }

    false
}

/// Check if a recursive deletion target is exclusively a standard temporary or build directory.
pub fn is_deletion_of_temp_folder(lower_cmd: &str) -> bool {
    const TEMP_FOLDERS: &[&str] = &[
        "node_modules",
        "target",
        "dist",
        "build",
        ".next",
        ".turbo",
        ".cache",
        "out",
        "coverage",
        "tmp",
        ".temp",
        ".parcel-cache",
    ];

    let tokens: Vec<&str> = lower_cmd.split_whitespace().collect();
    let mut targets = Vec::new();
    let mut past_rm = false;
    for token in tokens {
        if token == "rm" || token == "rmdir" {
            past_rm = true;
            continue;
        }
        if past_rm && !token.starts_with('-') {
            targets.push(token);
        }
    }

    if targets.is_empty() {
        return false;
    }

    targets.iter().all(|target| {
        let clean = target.trim_matches(['\'', '"', '/', '\\']);
        TEMP_FOLDERS.iter().any(|tf| {
            clean == *tf
                || clean.ends_with(&format!("/{tf}"))
                || clean.ends_with(&format!("\\{tf}"))
        })
    })
}

/// Robust detection of high-risk and destructive shell commands.
pub fn is_destructive_action(command: &str, _project_root: &Path) -> bool {
    if is_safe_routine_command(command) {
        return false;
    }

    let lower = command.to_lowercase();

    // 1. Sudo commands
    if lower.contains("sudo ") || lower.starts_with("sudo") {
        return true;
    }

    // 2. Piping remote scripts
    if (lower.contains("curl ") || lower.contains("wget "))
        && (lower.contains("| sh")
            || lower.contains("| bash")
            || lower.contains("| zsh")
            || lower.contains("|sh")
            || lower.contains("|bash"))
    {
        return true;
    }

    // 3. Forced git pushes and hard resets
    if lower.contains("git push --force")
        || lower.contains("git push -f")
        || lower.contains("git reset --hard")
        || lower.contains("git clean -")
    {
        return true;
    }

    // 4. Recursive deletions outside temp build folders
    if lower.contains("rm -rf")
        || lower.contains("rm -fr")
        || lower.contains("rm -r ")
        || lower.contains("rmdir ")
    {
        if is_deletion_of_temp_folder(&lower) {
            return false;
        }
        return true;
    }

    // 5. System-wide modifications outside cwd
    for sys_dir in [
        "/etc",
        "/usr",
        "/var",
        "/bin",
        "/sbin",
        "/System",
        "/Library",
        "~/.bashrc",
        "~/.zshrc",
        "~/.config",
    ] {
        if lower.contains(sys_dir) {
            return true;
        }
    }

    // 6. Dangerous device, format or fork bomb commands
    const DANGEROUS: &[&str] = &[
        "mkfs",
        "dd if=",
        ":(){",
        "drop table",
        "drop database",
        "truncate table",
        "shutdown",
        "reboot",
        "chmod -r 777",
        "> /dev/",
    ];
    if DANGEROUS.iter().any(|d| lower.contains(d)) {
        return true;
    }

    false
}

/// Backwards-compatible heuristic detection of destructive commands.
#[allow(dead_code)]
pub fn is_destructive(command: &str) -> bool {
    is_destructive_action(command, Path::new("."))
}

/// Ask the user to approve a sensitive or destructive action with a high-contrast prompt box.
///
/// Returns `true` when the action should proceed. Selecting
/// *Always allow for this session* flips the context into [`Permission::FullVibe`].
pub fn confirm(prompt: &str, ctx: &mut ToolContext) -> Result<bool> {
    if ctx.auto_accept() {
        return Ok(true);
    }

    // 1. Clear active line and sound terminal bell
    print!("\r\x1b[2K\x07");
    let _ = std::io::stdout().flush();

    let _listener_pause = if ctx.cancel_listener_active.load(Ordering::SeqCst) {
        ctx.cancel_input_pause.store(true, Ordering::SeqCst);
        while !ctx.cancel_input_paused.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Some(ListenerPauseGuard {
            pause: Arc::clone(&ctx.cancel_input_pause),
        })
    } else {
        None
    };

    let prompt_lines: Vec<&str> = prompt.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let card = if prompt_lines.is_empty() {
        crate::ui::render_action_card(
            "ACTION REQUIRED",
            &["Pulse wants to perform a sensitive action."],
        )
    } else {
        crate::ui::render_action_card("ACTION REQUIRED", &prompt_lines)
    };
    print!("{card}");
    let _ = std::io::stdout().flush();

    let response: String = dialoguer::Input::new()
        .with_prompt("Confirm [y/n/a]")
        .default("n".to_string())
        .interact_text()
        .map_err(|error| anyhow::anyhow!("permission prompt failed: {error}"))?;

    match response.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "a" | "always" => {
            ctx.set_mode(Permission::FullVibe);
            crate::ui::emit_step_success("Mode switched to [AUTO] for the rest of this session.");
            Ok(true)
        }
        _ => Ok(false),
    }
}

struct ListenerPauseGuard {
    pause: Arc<AtomicBool>,
}

impl Drop for ListenerPauseGuard {
    fn drop(&mut self) {
        self.pause.store(false, Ordering::SeqCst);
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
    out.push_str(&format!(
        "… [{} lines omitted] …\n",
        lines.len() - head - tail
    ));
    for line in &lines[lines.len() - tail..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}
