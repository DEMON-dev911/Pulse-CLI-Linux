//! # Pulse
//!
//! An ultra-fast, autonomous terminal coding agent — a vibe-coding REPL that
//! streams tokens from any OpenAI-compatible `/v1/chat/completions` router,
//! drives a native filesystem/shell/visual tool suite, speaks MCP, and injects
//! project skills into its own system prompt.
//!
//! ```text
//! pulse "add a retry wrapper around the HTTP client"
//! pulse --vibe --model auto
//! ```

mod agent;
mod api;
mod commands;
mod config;
mod mcp;
mod memory;
mod session;
mod skills;
mod tools;
mod ui;

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::Result;
use clap::Parser;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;
use rustyline::{
    Cmd, ConditionalEventHandler, Event, EventContext, EventHandler, KeyEvent, Modifiers,
};

use tools::Permission;

#[derive(Debug, Parser)]
#[command(
    name = "pulse",
    version,
    about = "Pulse — an ultra-fast, autonomous terminal coding agent",
    long_about = None
)]
struct Cli {
    /// One-shot prompt. Omit it to start the interactive REPL.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,

    /// LLM router API key.
    #[arg(short = 'k', long, value_name = "KEY")]
    api_key: Option<String>,

    /// OpenAI-compatible base URL, e.g. `http://127.0.0.1:31415/v1`.
    #[arg(short = 'u', long, value_name = "URL")]
    base_url: Option<String>,

    /// Model identifier. `auto` enables router-side failover selection.
    #[arg(short = 'm', long, value_name = "MODEL")]
    model: Option<String>,

    /// Auto-pilot: execute tools without asking for confirmation.
    #[arg(long, alias = "auto")]
    vibe: bool,

    /// Automatically approve all tool executions (alias for `--permission full-vibe`).
    #[arg(long, alias = "yolo")]
    yes: bool,

    /// Permission mode: `strict`, `balanced` or `full-vibe`.
    #[arg(long, value_name = "MODE")]
    permission: Option<String>,

    /// Print one response and exit; reads piped stdin when available.
    #[arg(short = 'p', long = "print")]
    print_mode: bool,

    /// Emit one structured JSON response (for one-shot / print execution).
    #[arg(long)]
    json: bool,

    /// Resume the most recent session for this working directory.
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,

    /// Resume a session ID, or select a recent session with an interactive picker.
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,

    /// Show file diffs and commands without performing mutations.
    #[arg(long)]
    dry_run: bool,

    /// Accent palette: `Electric Cyan`, `Neon Amber` or `Emerald`.
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,

    /// Run as if Pulse had been started inside this directory.
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    anyhow::ensure!(
        !(cli.continue_session && cli.resume.is_some()),
        "`--continue` and `--resume` cannot be used together"
    );
    let json_mode = cli.json;
    let quiet_mode = cli.print_mode || json_mode;
    let one_shot = !cli.prompt.is_empty() || cli.print_mode;
    anyhow::ensure!(
        !json_mode || one_shot,
        "`--json` requires `--print` or a one-shot PROMPT"
    );

    // 0. Load `.env` (project dir, then ~/.config/pulse/.env) before anything
    //    reads the environment.
    config::load_env(cli.cwd.as_deref());

    // Explicit flags pin a single endpoint, so auto-failover is bypassed.
    let manual = cli.api_key.is_some() || cli.base_url.is_some() || cli.model.is_some();

    // 1. Resolve configuration (flags → .pulse/config.json → ~/.config → env).
    let mut cfg = config::AppConfig::load(
        cli.api_key,
        cli.base_url,
        cli.model,
        cli.vibe || cli.yes,
        cli.cwd,
    )?;

    // 2. Apply the palette before anything is printed.
    let theme = cli.theme.as_deref().unwrap_or(cfg.theme.as_str());
    if ui::set_theme(theme).is_none() {
        ui::warn(&format!(
            "unknown theme `{theme}` — using {}",
            ui::DEFAULT_THEME
        ));
        ui::set_theme(ui::DEFAULT_THEME);
    }

    // 3. Health-check the provider chain and adopt the first reachable provider.
    let status = select_provider(&mut cfg, manual, quiet_mode).await;

    // 4. Build the router client against the selected endpoint.
    let client = api::ApiClient::new(&cfg)?;

    // 5. Cooperative cancellation: Ctrl+C aborts the in-flight turn instead of
    //    killing the process, so the REPL survives.
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_signal_listener(cancel.clone());

    let mut agent = agent::Agent::new(cfg, client, cancel, cli.dry_run)?;
    agent.set_print_mode(quiet_mode);

    if let Some(mode) = cli.permission.as_deref() {
        match Permission::from_name(mode) {
            Some(mode) => agent.set_permission(mode),
            None => ui::warn(&format!(
                "unknown permission mode `{mode}` — keeping the default"
            )),
        }
    }
    if cli.yes {
        agent.set_permission(Permission::FullVibe);
    }

    if let Some(requested) = cli.resume.as_deref() {
        let session = if requested.is_empty() {
            choose_session()?
        } else {
            session::load_by_id(requested)?
                .ok_or_else(|| anyhow::anyhow!("no saved session with ID `{requested}`"))?
        };
        agent.restore_session(session)?;
    } else if cli.continue_session {
        if let Some(session) = session::latest_for_cwd(agent.root())? {
            agent.restore_session(session)?;
        } else if !quiet_mode {
            ui::info("No saved session found for this working directory; starting a new session.");
        }
    }
    agent.load_mcp_config().await?;

    if !quiet_mode {
        let project_context = !agent::personas::read_pulse_context(agent.root()).is_empty();
        ui::print_banner(&agent.cfg, &status, project_context);
        if let Some((name, friendliness)) = agent.startup_greeting()? {
            ui::print_personalized_greeting(&name, &friendliness);
        }
    }

    // 5a. One-shot / print mode.
    if one_shot {
        let mut input = cli.prompt.join(" ");
        if cli.print_mode && !std::io::stdin().is_terminal() {
            let mut piped = String::new();
            std::io::stdin().read_to_string(&mut piped)?;
            if !piped.trim().is_empty() {
                if !input.is_empty() {
                    input.push_str("\n\n");
                }
                input.push_str(piped.trim_end());
            }
        }
        anyhow::ensure!(
            !input.trim().is_empty(),
            "print mode needs a prompt or piped stdin"
        );
        if !quiet_mode {
            ui::print_input_band(&input);
        }
        let message_start = agent.conv.len();
        let prompt_before = agent.stats.prompt_tokens;
        let completion_before = agent.stats.completion_tokens;
        if let Err(e) = agent.run_turn(&input).await {
            if quiet_mode {
                eprintln!("{e:#}");
            } else {
                ui::error(&format!("{e:#}"));
            }
            std::process::exit(1);
        }
        let response = agent.assistant_response_since(message_start).unwrap_or("");
        if json_mode {
            println!(
                "{}",
                serde_json::json!({
                    "response": response,
                    "tool_calls": agent.tool_calls_since(message_start),
                    "tokens": {
                        "prompt": agent.stats.prompt_tokens - prompt_before,
                        "completion": agent.stats.completion_tokens - completion_before,
                        "total": agent.stats.prompt_tokens - prompt_before
                            + agent.stats.completion_tokens - completion_before
                    },
                    "session_id": agent.session_id()
                })
            );
        } else if quiet_mode {
            println!("{response}");
        } else {
            println!();
            agent.print_session_summary();
        }
        return Ok(());
    }

    // 5b. Interactive REPL.
    let outcome = repl(&mut agent).await;

    println!();
    if !quiet_mode {
        agent.print_session_summary();
    }
    outcome
}

/// Health-check the provider chain and adopt the first reachable provider.
///
/// With `manual` set (explicit CLI flags) or `PULSE_AUTO_FALLBACK=false`, only
/// the statically-configured endpoint is probed. Otherwise the priority chain
/// is walked in order and Pulse fails over to the first provider that answers.
async fn select_provider(
    cfg: &mut config::AppConfig,
    manual: bool,
    quiet: bool,
) -> config::ProviderStatus {
    let active = if manual || !cfg.auto_fallback {
        api::provider::resolve(vec![cfg.configured_candidate()]).await
    } else {
        api::provider::resolve(cfg.provider_candidates()).await
    };

    match active {
        Some(active) => {
            cfg.apply_provider(&active.provider);
            config::ProviderStatus {
                model: active.provider.model.clone(),
                base_url: cfg.base_url.clone(),
                detail: active.probe.detail.clone(),
                latency_ms: active.probe.latency.as_millis(),
                fallback_note: active.fallback_note(),
            }
        }
        None => {
            if !manual && cfg.auto_fallback && !quiet {
                ui::warn(
                    "No LLM provider answered the health probe — using the configured default.",
                );
            }

            config::ProviderStatus {
                model: cfg.model.clone(),
                base_url: cfg.base_url.clone(),
                detail: "offline".to_string(),
                latency_ms: 0,
                fallback_note: None,
            }
        }
    }
}

fn choose_session() -> Result<session::SessionSnapshot> {
    let sessions = session::list()?;
    anyhow::ensure!(!sessions.is_empty(), "no saved sessions are available");
    let options = sessions
        .iter()
        .map(|s| {
            format!(
                "{} · {} · {}",
                s.session_id,
                s.cwd.display(),
                chrono::DateTime::from_timestamp_millis(s.timestamp_ms as i64)
                    .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "unknown time".to_string())
            )
        })
        .collect::<Vec<_>>();
    let selected = dialoguer::Select::new()
        .with_prompt("Resume a Pulse session")
        .items(&options)
        .default(0)
        .interact()?;
    session::load_by_id(&sessions[selected].session_id)?
        .ok_or_else(|| anyhow::anyhow!("selected session disappeared"))
}

/// Watch for SIGINT and flip the cancellation flag.
///
/// rustyline puts the terminal into raw mode while reading a line, so Ctrl+C is
/// delivered to the editor at the prompt (mapped to
/// [`ReadlineError::Interrupted`]). While a turn is running the terminal is back
/// in cooked mode, and this handler is what cancels the request.
fn spawn_signal_listener(flag: Arc<AtomicBool>) {
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                break;
            }
            flag.store(true, Ordering::SeqCst);
        }
    });
}

struct ModeCycleHandler {
    requested: Arc<AtomicBool>,
    pending_line: Arc<std::sync::Mutex<Option<String>>>,
}

impl ConditionalEventHandler for ModeCycleHandler {
    fn handle(
        &self,
        _event: &Event,
        _repeat: usize,
        _positive: bool,
        context: &EventContext,
    ) -> Option<Cmd> {
        self.requested.store(true, Ordering::SeqCst);
        if let Ok(mut line) = self.pending_line.lock() {
            *line = Some(context.line().to_string());
        }
        Some(Cmd::Interrupt)
    }
}

struct TurnKeyListener {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TurnKeyListener {
    fn start(
        cancel: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut raw_mode = true;
            while !thread_stop.load(Ordering::SeqCst) {
                if pause.load(Ordering::SeqCst) {
                    if raw_mode {
                        let _ = crossterm::terminal::disable_raw_mode();
                        raw_mode = false;
                    }
                    paused.store(true, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }

                paused.store(false, Ordering::SeqCst);
                if !raw_mode {
                    if crossterm::terminal::enable_raw_mode().is_err() {
                        break;
                    }
                    raw_mode = true;
                }
                if !crossterm::event::poll(std::time::Duration::from_millis(25)).unwrap_or(false) {
                    continue;
                }
                let Ok(crossterm::event::Event::Key(key)) = crossterm::event::read() else {
                    continue;
                };
                let interrupted = key.code == crossterm::event::KeyCode::Esc
                    || (key.code == crossterm::event::KeyCode::Char('c')
                        && key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL));
                if interrupted {
                    cancel.store(true, Ordering::SeqCst);
                    break;
                }
            }
            if raw_mode {
                let _ = crossterm::terminal::disable_raw_mode();
            }
            paused.store(false, Ordering::SeqCst);
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TurnKeyListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn repl(agent: &mut agent::Agent) -> Result<()> {
    let mut editor = DefaultEditor::new()
        .map_err(|e| anyhow::anyhow!("failed to initialise the line editor: {e}"))?;
    let cycle_requested = Arc::new(AtomicBool::new(false));
    let pending_line = Arc::new(std::sync::Mutex::new(None));
    editor.bind_sequence(
        KeyEvent::new('\t', Modifiers::SHIFT),
        EventHandler::Conditional(Box::new(ModeCycleHandler {
            requested: Arc::clone(&cycle_requested),
            pending_line: Arc::clone(&pending_line),
        })),
    );

    // Restore cross-session history from the global config directory.
    let history_file = config::history_path();
    if let Some(path) = &history_file {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = editor.load_history(path);
    }

    loop {
        // Fire any recurring automations whose timer elapsed while we waited.
        for task in agent.take_due() {
            ui::print_hint(&format!("scheduled task fired · {}", task.label));
            if let Err(e) = agent.run_turn(&task.prompt).await {
                ui::error(&format!("{e:#}"));
            }
        }

        let prompt = ui::prompt_string(&agent.cfg);

        let initial = pending_line.lock().ok().and_then(|mut line| line.take());
        let readline_result = if let Some(line) = initial.as_deref() {
            editor.readline_with_initial(&prompt, (line, ""))
        } else {
            editor.readline(&prompt)
        };
        print!("\x1b[0m");
        std::io::stdout().flush()?;
        match readline_result {
            Ok(line) => {
                if cycle_requested.swap(false, Ordering::SeqCst) {
                    let next = next_execution_mode(agent.execution_mode_label());
                    agent.set_execution_mode(next);
                    ui::print_execution_mode(agent.execution_mode_label());
                }
                let input = line.trim().to_string();
                if input.is_empty() {
                    continue;
                }
                let _ = editor.add_history_entry(input.as_str());

                if commands::is_command(&input) {
                    match commands::handle(&input, agent).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => ui::error(&format!("{e:#}")),
                    }
                    continue;
                }

                ui::print_ribbon(
                    agent.cfg.vibe,
                    agent.conv.len(),
                    agent.context_weight(),
                    agent.execution_mode_label(),
                );

                let cancel = agent.cancellation_flag();
                let pause = Arc::clone(&agent.ctx.cancel_input_pause);
                let paused = Arc::clone(&agent.ctx.cancel_input_paused);
                cancel.store(false, Ordering::SeqCst);
                let listener = TurnKeyListener::start(Arc::clone(&cancel), pause, paused)?;
                agent
                    .ctx
                    .cancel_listener_active
                    .store(true, Ordering::SeqCst);
                let turn_result = agent.run_turn(&input).await;
                listener.finish();
                agent
                    .ctx
                    .cancel_listener_active
                    .store(false, Ordering::SeqCst);
                if !cancel.load(Ordering::SeqCst) {
                    if let Err(e) = turn_result {
                        ui::error(&format!("{e:#}"));
                        ui::info("The session is still alive — try again or /clear.");
                    }
                }
            }
            Err(ReadlineError::Interrupted) => {
                if cycle_requested.swap(false, Ordering::SeqCst) {
                    if let Ok(mut line) = pending_line.lock() {
                        if line.is_none() {
                            *line = Some(String::new());
                        }
                    }
                    let next = next_execution_mode(agent.execution_mode_label());
                    agent.set_execution_mode(next);
                    ui::print_execution_mode(agent.execution_mode_label());
                    continue;
                }
                ui::info("Cancelled. Press Ctrl+D (or type /exit) to leave.");
                continue;
            }

            Err(ReadlineError::Eof) => {
                println!();
                break;
            }
            Err(e) => {
                ui::error(&format!("input error: {e}"));
                break;
            }
        }
    }

    if let Some(path) = &history_file {
        let _ = editor.save_history(path);
    }

    Ok(())
}

fn next_execution_mode(current: &str) -> &'static str {
    match current {
        "[PLAN]" => "edit",
        "[EDIT]" => "yolo",
        _ => "plan",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_json_and_resume_flags_parse() {
        let cli = Cli::try_parse_from([
            "pulse",
            "-p",
            "--json",
            "--resume",
            "session-123",
            "continue work",
        ])
        .unwrap();
        assert!(cli.print_mode);
        assert!(cli.json);
        assert_eq!(cli.resume.as_deref(), Some("session-123"));
        assert_eq!(cli.prompt, ["continue work"]);
    }

    #[test]
    fn resume_without_id_is_a_picker_request() {
        let cli = Cli::try_parse_from(["pulse", "--resume", "--print", "continue work"]).unwrap();
        assert_eq!(cli.resume.as_deref(), Some(""));
        assert!(cli.print_mode);
    }
}
