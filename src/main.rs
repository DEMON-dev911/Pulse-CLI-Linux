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
mod skills;
mod tools;
mod ui;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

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

    /// Permission mode: `strict`, `balanced` or `full-vibe`.
    #[arg(short = 'p', long, value_name = "MODE")]
    permission: Option<String>,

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

    // 0. Load `.env` (project dir, then ~/.config/pulse/.env) before anything
    //    reads the environment.
    config::load_env(cli.cwd.as_deref());

    // Explicit flags pin a single endpoint, so auto-failover is bypassed.
    let manual = cli.api_key.is_some() || cli.base_url.is_some() || cli.model.is_some();

    // 1. Resolve configuration (flags → .pulse/config.json → ~/.config → env).
    let mut cfg = config::AppConfig::load(cli.api_key, cli.base_url, cli.model, cli.vibe, cli.cwd)?;

    // 2. Apply the palette before anything is printed.
    let theme = cli.theme.as_deref().unwrap_or(cfg.theme.as_str());
    if ui::set_theme(theme).is_none() {
        ui::warn(&format!("unknown theme `{theme}` — using {}", ui::DEFAULT_THEME));
        ui::set_theme(ui::DEFAULT_THEME);
    }

    // 3. Health-check the provider chain and adopt the first reachable provider.
    let status = select_provider(&mut cfg, manual).await;

    // 4. Build the router client against the selected endpoint.
    let client = api::ApiClient::new(&cfg)?;

    ui::print_banner(&cfg, &status);

    // 5. Cooperative cancellation: Ctrl+C aborts the in-flight turn instead of
    //    killing the process, so the REPL survives.
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_signal_listener(cancel.clone())?;

    let mut agent = agent::Agent::new(cfg, client, cancel)?;

    if let Some(mode) = cli.permission.as_deref() {
        match Permission::from_name(mode) {
            Some(mode) => agent.set_permission(mode),
            None => ui::warn(&format!("unknown permission mode `{mode}` — keeping the default")),
        }
    }

    // 5a. One-shot mode.
    if !cli.prompt.is_empty() {
        let input = cli.prompt.join(" ");
        ui::print_input_band(&input);
        if let Err(e) = agent.run_turn(&input).await {
            ui::error(&format!("{e:#}"));
            std::process::exit(1);
        }
        println!();
        agent.print_session_summary();
        return Ok(());
    }

    // 5b. Interactive REPL.
    let outcome = repl(&mut agent).await;

    println!();
    agent.print_session_summary();
    outcome
}

/// Health-check the provider chain and adopt the first reachable provider.
///
/// With `manual` set (explicit CLI flags) or `PULSE_AUTO_FALLBACK=false`, only
/// the statically-configured endpoint is probed. Otherwise the priority chain
/// is walked in order and Pulse fails over to the first provider that answers.
async fn select_provider(cfg: &mut config::AppConfig, manual: bool) -> config::ProviderStatus {
    let active = if manual || !cfg.auto_fallback {
        api::provider::resolve(vec![cfg.configured_candidate()]).await
    } else {
        api::provider::resolve(cfg.provider_candidates()).await
    };

    match active {
        Some(active) => {
            cfg.apply_provider(&active.provider);
            config::ProviderStatus {
                label: active.provider.label.to_string(),
                model: active.provider.model.clone(),
                base_url: cfg.base_url.clone(),
                detail: active.probe.detail.clone(),
                latency_ms: active.probe.latency.as_millis(),
                fallback_note: active.fallback_note(),
            }
        }
        None => {
            if !manual && cfg.auto_fallback {
                ui::warn(
                    "No LLM provider answered the health probe — using the configured default.",
                );
            }
            config::ProviderStatus {
                label: config::label_for_url(&cfg.base_url).to_string(),
                model: cfg.model.clone(),
                base_url: cfg.base_url.clone(),
                detail: "offline".to_string(),
                latency_ms: 0,
                fallback_note: None,
            }
        }
    }
}

/// Watch for interrupt and termination signals and cancel the active turn.
///
/// rustyline puts the terminal into raw mode while reading a line, so Ctrl+C is
/// delivered to the editor at the prompt (mapped to
/// [`ReadlineError::Interrupted`]). While a turn is running the terminal is back
/// in cooked mode, and this handler is what cancels the request.
fn spawn_signal_listener(flag: Arc<AtomicBool>) -> Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to register SIGTERM handler")?;

    tokio::spawn(async move {
        loop {
            #[cfg(unix)]
            let received = tokio::select! {
                result = tokio::signal::ctrl_c() => result.is_ok(),
                signal = terminate.recv() => signal.is_some(),
            };
            #[cfg(not(unix))]
            let received = tokio::signal::ctrl_c().await.is_ok();

            if !received {
                break;
            }
            flag.store(true, Ordering::SeqCst);
        }
    });
    Ok(())
}

async fn repl(agent: &mut agent::Agent) -> Result<()> {
    let mut editor = DefaultEditor::new()
        .map_err(|e| anyhow::anyhow!("failed to initialise the line editor: {e}"))?;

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

        match editor.readline(&prompt) {
            Ok(line) => {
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

                ui::print_input_band(&input);
                ui::print_ribbon(agent.cfg.vibe);

                if let Err(e) = agent.run_turn(&input).await {
                    ui::error(&format!("{e:#}"));
                    ui::info("The session is still alive — try again or /clear.");
                }
            }
            Err(ReadlineError::Interrupted) => {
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
