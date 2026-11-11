//! # Pulse — shell tooling
//!
//! Spawns subprocesses through `sh -c` (or `cmd /C` on Windows), streams their
//! output live to the user, enforces a hard timeout, and captures everything for
//! the model.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use colored::Colorize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

use super::{
    clamp_lines, clamp_output, confirm, is_destructive, optional_bool, optional_usize, required_str,
    ToolContext, ToolOutcome, MAX_TOOL_OUTPUT,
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
    pub duration: Duration,
}

impl CmdResult {
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out
    }

    /// Human-readable status token used in card footers.
    pub fn status_label(&self) -> String {
        if self.timed_out {
            "timed out".to_string()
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
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }
}

/// Drain a child stream line-by-line, echoing to the terminal while buffering.
async fn pump<R>(reader: R, is_stderr: bool, echo: bool) -> Result<String>
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut bytes = Vec::new();
    let mut line = Vec::new();
    loop {
        let count = reader
            .read_until(b'\n', &mut line)
            .await
            .context("failed to capture subprocess output")?;
        if count == 0 {
            break;
        }
        if echo {
            let text = String::from_utf8_lossy(&line);
            if is_stderr {
                eprint!("{}", text.bright_black());
            } else {
                print!("{}", text.bright_black());
            }
        }
        bytes.extend_from_slice(&line);
        line.clear();
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Run a command in `cwd`, streaming output when `echo` is set.
pub async fn execute(command: &str, timeout_secs: u64, cwd: &Path, echo: bool) -> Result<CmdResult> {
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

    let stdout_handle = child.stdout.take().map(|s| tokio::spawn(pump(s, false, echo)));
    let stderr_handle = child.stderr.take().map(|s| tokio::spawn(pump(s, true, echo)));

    // NOTE: the wait future is bound to a variable so the mutable borrow of
    // `child` ends before the timeout branch may kill it.
    let wait = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), child.wait()).await;

    let (exit_code, timed_out) = match wait {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(e)) => return Err(e).context("failed while waiting for the child process"),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            (None, true)
        }
    };

    let stdout = match stdout_handle {
        Some(h) => h.await.context("stdout capture task failed")??,
        None => String::new(),
    };
    let stderr = match stderr_handle {
        Some(h) => h.await.context("stderr capture task failed")??,
        None => String::new(),
    };

    Ok(CmdResult { exit_code, stdout, stderr, timed_out, duration: started.elapsed() })
}

/// `run_command` — the model-facing shell tool.
pub async fn run_command(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let command = required_str(args, "command")?;
    let timeout = optional_usize(args, "timeout_secs")
        .unwrap_or(ctx.default_timeout as usize)
        .clamp(1, 3600) as u64;
    let full_output = optional_bool(args, "full_output").unwrap_or(false);

    // Safety intercept for destructive commands.
    if is_destructive(&command) && ctx.gates_shell() {
        let approved = confirm(
            &format!("Pulse wants to run a potentially destructive command:\n    {command}\nProceed?"),
            ctx,
        )?;
        if !approved {
            return Ok(ToolOutcome::failure(
                format!("denied · {command}"),
                "User declined to run this command. Choose a non-destructive alternative or ask the user."
                    .to_string(),
            ));
        }
    }

    ui::emit_tool_header("bash", &serde_json::json!({ "command": &command }));

    let result = execute(&command, timeout, &ctx.project_root, true).await?;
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
    let payload = if full_output {
        payload
    } else {
        clamp_output(&payload, MAX_TOOL_OUTPUT)
    };

    let summary = format!("{command} · {status} · {:.2}s", elapsed.as_secs_f64());
    Ok(if succeeded {
        ToolOutcome::success(summary, payload)
    } else {
        ToolOutcome::failure(summary, payload)
    })
}

/// `view_git_diff` — working-tree summary for context injection.
pub async fn view_git_diff(_args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    ui::emit_tool_header("git", &serde_json::json!({ "command": "diff" }));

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

    let changed = status.stdout.lines().skip(1).filter(|l| !l.trim().is_empty()).count();

    Ok(ToolOutcome::success(
        format!("{changed} changed path(s)"),
        clamp_output(&payload, MAX_TOOL_OUTPUT),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::{Permission, ToolContext, MAX_TOOL_OUTPUT};

    #[tokio::test]
    async fn execute_captures_all_lines_from_both_streams() {
        let command = "i=0; while [ \"$i\" -lt 150 ]; do printf 'line-%03d\\n' \"$i\"; i=$((i + 1)); done; printf 'stderr-marker\\n' >&2";
        let result = execute(command, 10, Path::new("."), false)
            .await
            .expect("shell command should run");

        assert!(result.succeeded());
        assert_eq!(result.stdout.lines().count(), 150);
        assert!(result.stdout.contains("line-000"));
        assert!(result.stdout.contains("line-149"));
        assert_eq!(result.stderr, "stderr-marker\n");
    }

    #[tokio::test]
    async fn full_output_bypasses_the_tool_payload_limit() {
        let command = "i=0; while [ \"$i\" -lt 4100 ]; do printf 0123456789; i=$((i + 1)); done; printf END";
        let args = serde_json::json!({
            "command": command,
            "full_output": true,
        });
        let mut ctx = ToolContext::new(
            std::env::current_dir().expect("current directory should be available"),
            Permission::FullVibe,
            10,
        );

        let outcome = run_command(&args, &mut ctx)
            .await
            .expect("shell command should run");

        assert!(outcome.ok);
        assert!(outcome.content.len() > MAX_TOOL_OUTPUT);
        assert!(outcome.content.ends_with(&format!("{}END", "0123456789".repeat(4100))));
        assert!(!outcome.content.contains("output truncated"));
    }
}
