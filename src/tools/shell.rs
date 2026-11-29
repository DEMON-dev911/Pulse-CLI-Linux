//! # Pulse — shell tooling
//!
//! Spawns subprocesses through `sh -c` (or `cmd /C` on Windows), streams their
//! output live to the user, enforces a hard timeout, and captures everything for
//! the model.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use colored::Colorize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

use super::{
    clamp_lines, clamp_output, confirm, is_destructive_action, optional_bool, optional_usize,
    required_str, Permission, ToolContext, ToolOutcome, MAX_TOOL_OUTPUT,
};
use crate::ui;

/// Lines retained per output stream before truncation (unless `full_output`).
const MAX_STREAM_LINES: usize = 100;

/// Captured result of a finished (or killed) subprocess.
#[derive(Debug, Clone)]
pub struct CmdResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration: Duration,
}

impl CmdResult {
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.cancelled
    }

    /// Human-readable status token used in card footers.
    pub fn status_label(&self) -> String {
        if self.timed_out {
            "timed out".to_string()
        } else if self.cancelled {
            "interrupted".to_string()
        } else {
            match self.exit_code {
                Some(0) => "Exit: 0".to_string(),
                Some(code) => format!("Exit: {code}"),
                None => "killed".to_string(),
            }
        }
    }
}

fn build_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        c
    }
    #[cfg(unix)]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c.process_group(0);
        c
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }
}

async fn terminate_child(child: &mut tokio::process::Child) -> Result<()> {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let pid = pid.to_string();
        let status = Command::new("taskkill.exe")
            .args(["/PID", pid.as_str(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("failed to terminate the Windows command process tree")?;
        if !status.success() {
            let _ = child.start_kill();
            let _ = child.wait().await;
            anyhow::bail!("taskkill.exe exited with {status} while terminating the process tree");
        }
        child
            .wait()
            .await
            .context("failed to reap the terminated Windows command")?;
        return Ok(());
    }

    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let process_group = libc::pid_t::try_from(pid)
                .context("child process ID is outside the process-group range")?;
            let result = unsafe { libc::kill(-process_group, libc::SIGKILL) };
            if result == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error).context("terminating command process group");
                }
            }
        } else {
            child
                .start_kill()
                .context("terminating command after its process ID became unavailable")?;
        }
    }

    #[cfg(not(any(windows, unix)))]
    child
        .start_kill()
        .context("failed to signal the command process")?;

    child
        .wait()
        .await
        .context("failed to reap the terminated command")?;
    Ok(())
}

/// Drain a child stream line-by-line, echoing to the terminal while buffering.
async fn pump<R>(reader: R, is_stderr: bool, echo: bool) -> String
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    let mut buffer = String::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if echo {
            if is_stderr {
                eprintln!("{}", line.bright_black());
            } else if let Some(status) = ui::local_preview_status(&line) {
                println!("{status}");
            } else {
                println!("{}", line.bright_black());
            }
        }
        buffer.push_str(&line);
        buffer.push('\n');
    }
    buffer
}

/// Run a command in `cwd`, streaming output when `echo` is set.
pub async fn execute(
    command: &str,
    timeout_secs: u64,
    cwd: &Path,
    echo: bool,
) -> Result<CmdResult> {
    execute_with_cancel(command, timeout_secs, cwd, echo, None).await
}

async fn execute_with_cancel(
    command: &str,
    timeout_secs: u64,
    cwd: &Path,
    echo: bool,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<CmdResult> {
    let started = Instant::now();

    let mut cmd = build_command(command);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn `{command}`"))?;

    let stdout_handle = child
        .stdout
        .take()
        .map(|s| tokio::spawn(pump(s, false, echo)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|s| tokio::spawn(pump(s, true, echo)));

    // NOTE: the wait future is bound to a variable so the mutable borrow of
    // `child` ends before the timeout branch may kill it.
    let wait = if let Some(cancel) = cancel {
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), child.wait()) => Some(result),
            _ = wait_for_cancel(cancel) => None,
        }
    } else {
        Some(tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), child.wait()).await)
    };

    let (exit_code, timed_out, cancelled) = match wait {
        None => {
            terminate_child(&mut child).await?;
            (None, false, true)
        }
        Some(Ok(Ok(status))) => (status.code(), false, false),
        Some(Ok(Err(e))) => return Err(e).context("failed while waiting for the child process"),
        Some(Err(_)) => {
            terminate_child(&mut child).await?;
            (None, true, false)
        }
    };

    let stdout = match stdout_handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    };
    let stderr = match stderr_handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    };

    Ok(CmdResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        cancelled,
        duration: started.elapsed(),
    })
}

async fn wait_for_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// `run_command` — the model-facing shell tool.
pub async fn run_command(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let command = required_str(args, "command")?;
    let timeout = optional_usize(args, "timeout_secs")
        .unwrap_or(ctx.default_timeout as usize)
        .clamp(1, 3600) as u64;
    let full_output = optional_bool(args, "full_output").unwrap_or(false);

    if ctx.planning_mode && !is_planning_read_only(&command) {
        return Ok(ToolOutcome::failure(
            "planning mode",
            "This command is not recognized as read-only and is blocked in Planning Mode.",
        ));
    }

    if ctx.dry_run {
        if ctx.quiet {
            eprintln!("dry run · would execute: {command}");
        } else {
            ui::print_hint(&format!("dry run · would execute: {command}"));
        }
        return Ok(ToolOutcome::success(
            format!("dry run · {command}"),
            format!("Dry run: command was not executed.\n$ {command}"),
        ));
    }

    let destructive = is_destructive_action(&command, &ctx.project_root);
    if ctx.mode == Permission::Strict || destructive {
        let prompt = if destructive {
            format!("Pulse wants to run a destructive command:\n  {command}")
        } else {
            format!("Run shell command:\n  {command}")
        };
        let approved = confirm(&prompt, ctx)?;
        if !approved {
            return Ok(ToolOutcome::failure(
                format!("denied · {command}"),
                "User declined to run this command. Choose a non-destructive alternative or ask the user."
                    .to_string(),
            ));
        }
    }

    if !ctx.quiet {
        ui::emit_tool_header("bash", &serde_json::json!({ "command": &command }));
    }

    let result = execute_with_cancel(
        &command,
        timeout,
        &ctx.project_root,
        !ctx.quiet,
        Some(Arc::clone(&ctx.cancel)),
    )
    .await?;
    let status = result.status_label();
    let succeeded = result.succeeded();
    let elapsed = result.duration;

    // Keep the payload small: a noisy build can emit tens of thousands of
    // lines, and serialising them all is pure latency.
    let stdout = if full_output {
        result.stdout
    } else {
        clamp_lines(&result.stdout, MAX_STREAM_LINES)
    };
    let stderr = if full_output {
        result.stderr
    } else {
        clamp_lines(&result.stderr, MAX_STREAM_LINES)
    };

    let mut payload = format!(
        "$ {command}\n{status} · ran for {:.2}s\n",
        elapsed.as_secs_f64()
    );
    if !stdout.trim().is_empty() {
        payload.push_str("\n--- stdout ---\n");
        payload.push_str(&stdout);
    }
    if !stderr.trim().is_empty() {
        payload.push_str("\n--- stderr ---\n");
        payload.push_str(&stderr);
    }
    if stdout.trim().is_empty() && stderr.trim().is_empty() {
        payload.push_str("(no output)\n");
    }
    let payload = clamp_output(&payload, MAX_TOOL_OUTPUT);

    let summary = format!("Ran {command} ({status} in {:.1}s)", elapsed.as_secs_f64());
    Ok(if succeeded {
        ToolOutcome::success(summary, payload)
    } else {
        ToolOutcome::failure(summary, payload)
    })
}

fn is_planning_read_only(command: &str) -> bool {
    if command.chars().any(|character| {
        matches!(
            character,
            ';' | '|' | '&' | '>' | '<' | '$' | '`' | '\n' | '(' | ')'
        )
    }) {
        return false;
    }
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    let args = words.collect::<Vec<_>>();
    match program {
        "pwd" | "ls" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" | "file" | "stat" | "du"
        | "df" => true,
        "git" => {
            if args.iter().any(|arg| {
                matches!(
                    *arg,
                    "--ext-diff" | "--output" | "--exec-path" | "-c" | "--paginate"
                )
            }) {
                return false;
            }
            match args.first().copied() {
                Some("status" | "diff" | "log" | "show") => true,
                Some("branch") => args.get(1) == Some(&"--show-current"),
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod planning_mode_tests {
    use super::is_planning_read_only;
    use std::path::Path;

    #[test]
    fn planning_mode_allows_only_simple_read_commands() {
        assert!(is_planning_read_only("git status --short"));
        assert!(is_planning_read_only("rg TODO src"));
        assert!(!is_planning_read_only("git checkout -- file.rs"));
        assert!(!is_planning_read_only("cat file.txt > copy.txt"));
        assert!(!is_planning_read_only("echo safe"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_terminates_the_entire_command_process_group() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let cancel = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancel);
        let signal_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            signal.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let result =
            super::execute_with_cancel("sleep 30 & wait", 5, Path::new("."), false, Some(cancel))
                .await
                .expect("cancellation should terminate the shell process group");
        signal_task
            .await
            .expect("cancellation signal task should finish");

        assert!(result.cancelled);
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

/// `view_git_diff` — working-tree summary for context injection.
pub async fn view_git_diff(_args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    if !ctx.quiet {
        ui::emit_tool_header("git", &serde_json::json!({ "command": "diff" }));
    }

    let status = execute("git status --porcelain=v1 -b", 30, &ctx.project_root, false).await?;
    if status.exit_code != Some(0) {
        return Ok(ToolOutcome::failure(
            "not a git repository",
            format!(
                "`git status` failed ({}).\n{}{}",
                status.status_label(),
                status.stdout,
                status.stderr
            ),
        ));
    }

    let dirty = status
        .stdout
        .lines()
        .skip(1) // first line is `## branch...`
        .any(|l| !l.trim().is_empty());

    if !dirty {
        return Ok(ToolOutcome::success(
            "working tree clean",
            format!("Working tree is clean.\n\n{}", status.stdout.trim()),
        ));
    }

    let stat = execute("git diff HEAD --stat", 60, &ctx.project_root, false).await?;
    let cached = execute("git diff --cached --stat", 60, &ctx.project_root, false).await?;
    let full = execute("git diff HEAD", 60, &ctx.project_root, false).await?;

    let mut payload = String::new();
    payload.push_str("## git status --porcelain -b\n");
    payload.push_str(status.stdout.trim_end());
    payload.push_str("\n\n## git diff HEAD --stat\n");
    payload.push_str(stat.stdout.trim_end());
    if !cached.stdout.trim().is_empty() {
        payload.push_str("\n\n## staged (git diff --cached --stat)\n");
        payload.push_str(cached.stdout.trim_end());
    }
    payload.push_str("\n\n## git diff HEAD\n");
    payload.push_str(&full.stdout);

    let changed = status
        .stdout
        .lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .count();

    Ok(ToolOutcome::success(
        format!("{changed} changed path(s)"),
        clamp_output(&payload, MAX_TOOL_OUTPUT),
    ))
}
