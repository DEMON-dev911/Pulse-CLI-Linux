//! # Pulse — slash-command router
//!
//! Every interactive command lives here, grouped into the six categories the
//! user sees in `/help`. Commands that do not need the model run entirely
//! client-side; only `/compact`, `/commit`, `/code-review`, `/ask`, `/goal`,
//! `/practice`, `/optimize` and `/grill-me` reach the router.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use copypasta::{ClipboardContext, ClipboardProvider};

use crate::agent::{personas, Agent, Persona};
use crate::api::truncate;
use crate::config;
use crate::mcp::McpServerConfig;
use crate::tools::{shell, Permission};
use crate::ui;

/// Does this input line dispatch to a slash command?
pub fn is_command(input: &str) -> bool {
    input.trim_start().starts_with('/')
}

/// Handle a slash command. Returns `false` when the REPL should exit.
pub async fn handle(input: &str, agent: &mut Agent) -> Result<bool> {
    let body = input.trim().trim_start_matches('/');
    let mut parts = body.split_whitespace();
    let command = parts.next().unwrap_or("").to_lowercase();
    let args: Vec<&str> = parts.collect();

    match command.as_str() {
        // -- workspace & agents ---------------------------------------------
        "help" | "h" | "?" => cmd_help(agent),
        "add-dir" | "adddir" | "mount" => cmd_add_dir(&args, agent),
        "agents" | "agent" | "persona" => cmd_agents(&args, agent),
        "ask" => cmd_ask(&args, agent).await,
        "clear" | "new" | "reset" => {
            if agent.conv.is_empty() {
                ui::info("History is already empty.");
            } else {
                agent.clear_history();
                ui::success("Conversation history cleared. System rules and skills retained.");
            }
        }

        // -- files & context -------------------------------------------------
        "artifact" | "artifacts" => cmd_artifact(&args, agent),
        "context" | "ctx" => cmd_context(agent),
        "compact" | "summarize" => cmd_compact(agent).await,
        "copy" => cmd_copy(agent),
        "diff" => cmd_diff(agent).await,
        "open" | "edit" => cmd_open(&args, agent),
        "rename" => cmd_rename(&args, agent),

        // -- tasks, planning & self-correction -------------------------------
        "planning" | "plan" => {
            let on = agent.toggle_plan_mode();
            if on {
                ui::success("Plan-first mode ON — Pulse will blueprint changes before editing.");
            } else {
                ui::info("Plan-first mode OFF — Pulse will edit directly.");
            }
        }
        "goal" => cmd_goal(&args, agent).await,
        "rewind" | "undo" => match agent.undo() {
            Ok(message) => ui::success(&message),
            Err(e) => ui::error(&format!("{e:#}")),
        },
        "tasks" => cmd_tasks(agent),
        "schedule" => cmd_schedule(&args, agent),
        "grill-me" | "grill" => cmd_grill(&args, agent).await,

        // -- settings, system & MCP ------------------------------------------
        "config" | "settings" => cmd_config(agent),
        "model" => cmd_model(&args, agent).await,
        "mcp" => cmd_mcp(&args, agent).await,
        "permissions" | "permission" | "perms" => cmd_permissions(&args, agent),
        "theme" => cmd_theme(&args, agent),

        // -- skills & self-improvement ---------------------------------------
        "skills" | "skill" => cmd_skills(&args, agent),
        "practice" => cmd_practice(&args, agent).await,
        "optimize" => agent.run_framed(personas::optimize_brief()).await?,
        "review" | "code-review" | "codereview" | "audit" => cmd_code_review(agent).await,
        "remember" | "learn" => cmd_remember(&args, agent),

        // -- git & utilities --------------------------------------------------
        "status" => cmd_status(agent).await,
        "commit" => cmd_commit(&args, agent).await,
        "push" => cmd_git_remote("push", agent).await,
        "pull" => cmd_git_remote("pull", agent).await,
        "doctor" => cmd_doctor(agent).await,
        "usage" | "cost" => agent.print_session_summary(),
        "init" => cmd_init(agent),
        "vibe" | "auto" => {
            if agent.toggle_vibe() {
                ui::success("Auto-pilot ON — tools execute without confirmation.");
            } else {
                ui::info("Auto-pilot OFF — destructive actions will prompt first.");
            }
        }
        "exit" | "quit" | "q" => {
            ui::info("Goodbye.");
            return Ok(false);
        }
        other => ui::warn(&format!("Unknown command `/{other}` — try /help")),
    }

    println!();
    Ok(true)
}

// ---------------------------------------------------------------------------
// /help
// ---------------------------------------------------------------------------

const SECTIONS: [(&str, &[(&str, &str)]); 6] = [
    (
        "Workspace & agents",
        &[
            ("/add-dir <path>", "mount an external directory into the sandbox"),
            ("/agents [name]", "list or switch personas (general/architect/frontend/auditor)"),
            ("/ask <question>", "one-off question, never written to history"),
            ("/clear, /new", "clear history, keep system rules and skills"),
        ],
    ),
    (
        "Files & context",
        &[
            ("/artifact [save <n>]", "files touched this session; save the transcript"),
            ("/context", "token capacity, system weight and headroom"),
            ("/compact", "condense the transcript into a dense engineering brief"),
            ("/copy", "copy the last response to the OS clipboard"),
            ("/diff", "coloured diff of staged and unstaged changes"),
            ("/open <file>", "open in $EDITOR, or preview it here"),
            ("/rename <name>", "name and save the session transcript"),
        ],
    ),
    (
        "Tasks, planning & self-correction",
        &[
            ("/planning", "toggle blueprint-before-edit mode"),
            ("/goal <description>", "autonomous loop until the build and tests pass"),
            ("/rewind, /undo", "revert the most recent file mutation"),
            ("/tasks", "recurring automations and pending snapshots"),
            ("/schedule [<n>s <prompt>]", "recurring automation; `cancel <n>` to stop"),
            ("/grill-me [topic]", "interview me before writing code"),
        ],
    ),
    (
        "Settings, system & MCP",
        &[
            ("/config", "prompt for gateway URL, model and read ceiling"),
            ("/model [name]", "switch model on the fly (no arg lists them)"),
            ("/mcp list|add|remove|test", "manage STDIO MCP servers"),
            ("/permissions [mode]", "strict / balanced / full-vibe; no argument cycles"),
            ("/theme [name]", "cycle Electric Cyan · Neon Amber · Emerald"),
        ],
    ),
    (
        "Skills & self-improvement",
        &[
            ("/skills", "list loaded skills and which are active"),
            ("/skills add <name> <path>", "ingest a skill markdown file or directory"),
            ("/practice <skill>", "worked example driven by a skill's rules"),
            ("/optimize", "measured performance and size pass"),
            ("/review, /code-review", "multi-file correctness, security and test audit"),
            ("/remember <rule>", "pin a rule into the project's learned skill"),
        ],
    ),
    (
        "Git & utilities",
        &[
            ("/status", "git status with changes highlighted"),
            ("/commit [message]", "stage everything and commit conventionally"),
            ("/push, /pull", "remote synchronisation"),
            ("/doctor", "gateway, git, browser and write-permission diagnostics"),
            ("/usage, /cost", "turns, tokens and session telemetry"),
            ("/exit, /quit", "leave Pulse and print the summary"),
        ],
    ),
];

fn cmd_help(agent: &Agent) {
    println!("{}", ui::accent_bold("Pulse — slash commands"));

    for (title, rows) in SECTIONS {
        println!();
        println!("{}", ui::accent_bold(title));
        for (name, desc) in rows {
            let padded = format!("{name:<28}");
            println!("  {} {}", ui::accent(&padded), desc);
        }
    }

    println!();
    println!("{}", ui::accent_bold("Keybindings"));
    for (key, desc) in [
        ("Enter", "submit the current line"),
        ("Up / Down", "navigate input history"),
        ("Left / Right", "move the cursor"),
        ("Ctrl+C", "cancel the in-flight turn"),
        ("Ctrl+D", "exit Pulse"),
    ] {
        let padded = format!("{key:<28}");
        println!("  {} {}", ui::accent(&padded), desc);
    }

    println!();
    println!("{}", ui::accent_bold("Configuration"));
    let cfg = &agent.cfg;
    let row = |label: &str, value: String| {
        println!("  {:<16} {}", label, value);
    };
    row("model", cfg.model.clone());
    row("endpoint", cfg.base_url.clone());
    row("api key", cfg.masked_key());
    row("persona", agent.persona.label().to_string());
    row("permissions", agent.ctx.mode.id().to_string());
    row("plan mode", if agent.plan_mode { "on".into() } else { "off".into() });
    row("theme", ui::palette().name.to_string());
    row("sandbox", cfg.project_root.display().to_string());
    row("mounted dirs", agent.ctx.extra_roots.len().to_string());
    row("tools", agent.tools.len().to_string());
    row("skills", agent.skills.all().len().to_string());
    row("mcp servers", agent.mcp.list().len().to_string());
    row(
        "max read",
        ui::human_size(cfg.max_read_bytes),
    );
    let global = config::global_config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(unavailable)".to_string());
    row("global config", global);
}

// ---------------------------------------------------------------------------
// Workspace & agents
// ---------------------------------------------------------------------------

fn cmd_add_dir(args: &[&str], agent: &mut Agent) {
    let Some(raw) = args.first() else {
        ui::warn("usage: /add-dir <path>");
        return;
    };
    let expanded = expand_tilde(raw);
    let candidate = PathBuf::from(&expanded);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        agent.cfg.project_root.join(candidate)
    };
    let absolute = config::normalize_path(&absolute);

    if !absolute.is_dir() {
        ui::error(&format!("no such directory: {}", absolute.display()));
        return;
    }
    if agent.add_root(absolute.clone()) {
        ui::success(&format!("mounted {} into the workspace sandbox", absolute.display()));
    } else if absolute == config::normalize_path(&agent.cfg.project_root) {
        ui::info("that is the project root — always available");
    } else {
        ui::info(&format!("{} is already mounted", absolute.display()));
    }
}

fn cmd_agents(args: &[&str], agent: &mut Agent) {
    if let Some(name) = args.first() {
        let persona = if matches!(*name, "next" | "cycle") {
            agent.persona.cycle()
        } else {
            match Persona::from_name(name) {
                Some(persona) => persona,
                None => {
                    ui::warn(&format!(
                        "unknown persona `{name}` — try general, architect, frontend, auditor or `next`"
                    ));
                    return;
                }
            }
        };
        agent.set_persona(persona);
        ui::success(&format!(
            "persona → {} — {}",
            persona.label(),
            persona.describe()
        ));
        return;
    }

    println!("{}", ui::accent_bold("Agent personas"));
    for persona in Persona::ALL {
        let marker = if persona == agent.persona { ui::ok("●") } else { ui::muted("○") };
        let padded = format!("{:<22}", persona.label());
        println!("  {marker} {} {}", ui::accent(&padded), ui::muted(persona.describe()));
    }
    println!();
    ui::info(&format!(
        "switch with /agents <name> — current persona: {}",
        agent.persona.id()
    ));
}

async fn cmd_ask(args: &[&str], agent: &mut Agent) {
    if args.is_empty() {
        ui::warn("usage: /ask <question>");
        return;
    }
    let question = args.join(" ");
    let spinner = ui::spinner("Asking");
    let answer = agent.ask(&question).await;
    spinner.finish_and_clear();

    match answer {
        Ok(text) if !text.trim().is_empty() => {
            println!("{}", ui::accent_bold("Answer"));
            ui::print_assistant_message(text.trim());
            ui::print_hint("(not saved to session history)");
        }
        Ok(_) => ui::warn("The model returned an empty answer."),
        Err(e) => ui::error(&format!("{e:#}")),
    }
}

// ---------------------------------------------------------------------------
// Files & context
// ---------------------------------------------------------------------------

fn cmd_artifact(args: &[&str], agent: &Agent) {
    if let Some(sub) = args.first() {
        if matches!(*sub, "save" | "export") {
            let name = args.get(1).copied().unwrap_or("artifacts");
            match agent.save_session(name) {
                Ok(path) => ui::success(&format!(
                    "session transcript written to {}",
                    ui::rel_path(&agent.cfg.project_root, &path)
                )),
                Err(e) => ui::error(&format!("{e:#}")),
            }
            return;
        }
    }

    if agent.touched.is_empty() {
        ui::info("No artifacts touched yet in this session.");
        return;
    }

    println!("{}", ui::accent_bold("Artifacts touched this session"));
    for path in &agent.touched {
        let rel = ui::rel_path(&agent.cfg.project_root, path);
        let size = std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);
        let state = if path.exists() { "" } else { " (deleted)" };
        let padded = format!("{:<44}", rel);
        println!(
            "  {} {}{state}",
            ui::accent(&padded),
            ui::muted(&ui::human_size(size))
        );
    }
    println!();
    ui::info("save the transcript with /artifact save <name>");
}

fn cmd_context(agent: &Agent) {
    let conv = &agent.conv;
    println!("{}", ui::accent_bold("Context window"));
    let row = |label: &str, value: String| {
        println!("  {:<18} {}", label, value);
    };
    row("model", agent.cfg.model.clone());
    row(
        "window",
        format!("≈{} tokens (assumed)", ui::human_count(conv.window() as u64)),
    );
    row(
        "system prompt",
        format!(
            "{} B · ≈{} tokens",
            ui::human_count(conv.system_bytes() as u64),
            ui::human_count((conv.system_bytes() / 4) as u64)
        ),
    );
    row(
        "conversation",
        format!(
            "{} messages · {} B · ≈{} tokens",
            conv.len(),
            ui::human_count(conv.body_bytes() as u64),
            ui::human_count((conv.body_bytes() / 4) as u64)
        ),
    );
    row("loaded files", format!("{} touched this session", agent.touched.len()));
    row(
        "active skills",
        if agent.requested_skills.is_empty() {
            "auto-selected".to_string()
        } else {
            agent.requested_skills.join(", ")
        },
    );
    row(
        "headroom",
        format!(
            "≈{} tokens · {:.0}% free",
            ui::human_count(conv.headroom_tokens() as u64),
            (1.0 - conv.pressure()) * 100.0
        ),
    );
    if conv.pressure() > 0.75 {
        println!();
        ui::warn("Context is filling up — consider /compact or /clear.");
    }
}

async fn cmd_compact(agent: &mut Agent) {
    match agent.compact().await {
        Ok(message) => ui::success(&message),
        Err(e) => ui::error(&format!("compaction failed: {e:#}")),
    }
}

fn cmd_copy(agent: &Agent) {
    let Some(text) = agent.conv.last_assistant_message() else {
        ui::warn("There is no assistant response to copy yet.");
        return;
    };
    match ClipboardContext::new().and_then(|mut ctx| ctx.set_contents(text.to_string())) {
        Ok(()) => ui::success(&format!(
            "copied {} characters to the clipboard",
            ui::human_count(text.chars().count() as u64)
        )),
        Err(e) => ui::error(&format!("clipboard unavailable: {e}")),
    }
}

async fn cmd_diff(agent: &Agent) {
    let root = agent.cfg.project_root.clone();
    let diff = match shell::execute("git diff HEAD", 60, &root, false).await {
        Ok(result) => result,
        Err(e) => {
            ui::error(&format!("git diff failed: {e:#}"));
            return;
        }
    };
    if diff.stdout.trim().is_empty() {
        ui::info("No changes against HEAD.");
        return;
    }
    let stat = shell::execute("git diff HEAD --stat", 30, &root, false)
        .await
        .map(|r| r.stdout)
        .unwrap_or_default();
    println!("{}", ui::accent_bold("Working-tree diff"));
    print_colored_diff(stat.trim_end());
    println!();
    print_colored_diff(&diff.stdout);
}

fn cmd_open(args: &[&str], agent: &Agent) {
    let Some(raw) = args.first() else {
        ui::warn("usage: /open <file>");
        return;
    };
    let path = match crate::tools::resolve_path(&agent.ctx, raw) {
        Ok(path) => path,
        Err(e) => {
            ui::error(&format!("{e:#}"));
            return;
        }
    };
    if !path.is_file() {
        ui::error(&format!("no such file: {}", path.display()));
        return;
    }

    let editor = std::env::var("PULSE_EDITOR")
        .ok()
        .or_else(|| std::env::var("EDITOR").ok())
        .filter(|s| !s.trim().is_empty());

    if let Some(editor) = editor {
        let mut parts = editor.split_whitespace();
        let binary = parts.next().unwrap_or("vi");
        let extra: Vec<&str> = parts.collect();
        match std::process::Command::new(binary).args(extra).arg(&path).status() {
            Ok(_) => {
                ui::info(&format!("closed {}", ui::rel_path(&agent.cfg.project_root, &path)));
                return;
            }
            Err(e) => {
                ui::error(&format!("could not launch `{editor}` ({e}) — previewing instead"));
            }
        }
    }

    preview_file(&agent.cfg.project_root, &path);
}

fn cmd_rename(args: &[&str], agent: &mut Agent) {
    let Some(name) = args.first() else {
        ui::warn("usage: /rename <name>");
        return;
    };
    let name = name.to_string();
    match agent.save_session(&name) {
        Ok(path) => {
            agent.session_name = name.clone();
            ui::success(&format!(
                "session renamed to `{name}` → {}",
                ui::rel_path(&agent.cfg.project_root, &path)
            ));
        }
        Err(e) => ui::error(&format!("{e:#}")),
    }
}

// ---------------------------------------------------------------------------
// Tasks, planning & self-correction
// ---------------------------------------------------------------------------

async fn cmd_goal(args: &[&str], agent: &mut Agent) {
    if args.is_empty() {
        ui::warn("usage: /goal <description>");
        return;
    }
    let goal = args.join(" ");
    ui::info(&format!("autonomous goal mode: {goal}"));
    if let Err(e) = agent.run_goal(&goal).await {
        ui::error(&format!("{e:#}"));
    }
}

fn cmd_tasks(agent: &Agent) {
    println!("{}", ui::accent_bold("Tasks"));
    if agent.schedule.is_empty() {
        println!("  {} {}", ui::muted("○"), ui::muted("no recurring automations"));
    } else {
        for (i, task) in agent.schedule.iter().enumerate() {
            println!(
                "  {} #{} {} — every {:.0}s, next in {:.0}s",
                ui::ok("●"),
                i,
                truncate(&task.label, 60),
                task.interval.as_secs_f64(),
                task.due_in()
            );
        }
    }

    println!();
    println!("{}", ui::accent_bold("Undo stack (LIFO)"));
    if agent.ctx.snapshots.is_empty() {
        println!("  {} {}", ui::muted("○"), ui::muted("no file mutations recorded"));
    } else {
        for snapshot in &agent.ctx.snapshots {
            let rel = ui::rel_path(&agent.cfg.project_root, snapshot.path());
            let verb = if snapshot.is_creation() { "created" } else { "modified" };
            println!("  {} {} {}", ui::ok("●"), ui::accent(&rel), ui::muted(verb));
        }
    }

    println!();
    println!(
        "  {} artifacts touched: {}",
        ui::muted("○"),
        agent.touched.len()
    );
}

fn cmd_schedule(args: &[&str], agent: &mut Agent) {
    match args.first().copied() {
        None => cmd_tasks(agent),
        Some("cancel") | Some("stop") | Some("remove") => {
            let Some(index) = args.get(1).and_then(|v| v.parse::<usize>().ok()) else {
                ui::warn("usage: /schedule cancel <n>");
                return;
            };
            if agent.cancel_schedule(index) {
                ui::success(&format!("cancelled automation #{index}"));
            } else {
                ui::warn(&format!("no automation #{index}"));
            }
        }
        Some("list") => cmd_tasks(agent),
        Some(_) => {
            let Some(interval) = args.first().and_then(|v| parse_interval(v)) else {
                ui::warn("usage: /schedule <30s|5m|2h> <prompt>   (or /schedule cancel <n>)");
                return;
            };
            let prompt = args[1..].join(" ");
            if prompt.trim().is_empty() {
                ui::warn("usage: /schedule <30s|5m|2h> <prompt>");
                return;
            }
            let label = agent.add_schedule(interval, prompt);
            ui::success(&format!(
                "scheduled `{label}` every {:.0}s — it fires while the REPL is idle",
                interval.as_secs_f64()
            ));
        }
    }
}

async fn cmd_grill(args: &[&str], agent: &mut Agent) {
    let topic = args.join(" ");
    if let Err(e) = agent.run_framed(&personas::interview_brief(&topic)).await {
        ui::error(&format!("{e:#}"));
    }
}

// ---------------------------------------------------------------------------
// Settings, system & MCP
// ---------------------------------------------------------------------------

fn cmd_config(agent: &mut Agent) {
    let theme = dialoguer::theme::ColorfulTheme::default();

    let base_url = dialoguer::Input::<String>::with_theme(&theme)
        .with_prompt("Gateway base URL")
        .default(agent.cfg.base_url.clone())
        .interact_text()
        .unwrap_or_else(|_| agent.cfg.base_url.clone());

    let model = dialoguer::Input::<String>::with_theme(&theme)
        .with_prompt("Model")
        .default(agent.cfg.model.clone())
        .interact_text()
        .unwrap_or_else(|_| agent.cfg.model.clone());

    let max_read = dialoguer::Input::<String>::with_theme(&theme)
        .with_prompt("Max bytes per read_file")
        .default(agent.cfg.max_read_bytes.to_string())
        .interact_text()
        .unwrap_or_else(|_| agent.cfg.max_read_bytes.to_string());

    let max_read = max_read
        .trim()
        .parse::<usize>()
        .unwrap_or(agent.cfg.max_read_bytes)
        .max(1_000);

    let base_url = base_url.trim().to_string();
    let model = model.trim().to_string();
    if base_url.is_empty() || model.is_empty() {
        ui::error("base URL and model may not be empty — nothing changed.");
        return;
    }

    agent.set_base_url(base_url);
    agent.set_model(model);
    agent.set_max_read_bytes(max_read);

    match agent.cfg.save_global() {
        Ok(path) => ui::success(&format!(
            "configuration saved to {}",
            path.display()
        )),
        Err(e) => ui::error(&format!("could not persist the configuration: {e:#}")),
    }
}

async fn cmd_model(args: &[&str], agent: &mut Agent) {
    if args.is_empty() {
        let spinner = ui::spinner("Fetching available models");
        let models = crate::api::list_models(&agent.api).await;
        spinner.finish_and_clear();
        match models {
            Ok(list) if !list.is_empty() => {
                println!("{}", ui::accent_bold("Available models"));
                for (id, owner) in list {
                    let marker = if id == agent.cfg.model {
                        ui::ok("●")
                    } else {
                        ui::muted("○")
                    };
                    println!("  {marker} {id} {}", ui::muted(&format!("({owner})")));
                }
                println!();
                ui::info("switch with /model <name>");
            }
            Ok(_) => ui::warn("The router returned no models."),
            Err(e) => ui::error(&format!("could not list models: {e:#}")),
        }
        return;
    }

    let requested = args.join(" ");
    agent.set_model(requested.clone());
    ui::success(&format!("model switched to `{requested}`"));
}

async fn cmd_mcp(args: &[&str], agent: &mut Agent) {
    match args.first().copied() {
        None | Some("list") => {
            println!("{}", ui::accent_bold("MCP servers"));
            let servers = agent.mcp.list();
            if servers.is_empty() {
                println!("  {} {}", ui::muted("○"), ui::muted("no servers registered"));
                println!();
                ui::info("add one with /mcp add <name> <command> [args...]");
                return;
            }
            for server in servers {
                let healthy = server.status == "connected";
                let marker = if healthy { ui::ok("●") } else { ui::err_text("✖") };
                println!(
                    "  {marker} {} — {} tool(s) · {} · {}",
                    ui::accent(&format!("{:<16}", server.name)),
                    server.tool_count,
                    ui::muted(&server.status),
                    ui::muted(&server.command)
                );
            }
        }
        Some("add") => {
            if args.len() < 3 {
                ui::warn("usage: /mcp add <name> <command> [args...]");
                return;
            }
            let cfg = McpServerConfig {
                name: args[1].to_string(),
                command: args[2].to_string(),
                args: args[3..].iter().map(|s| s.to_string()).collect(),
            };
            let name = cfg.name.clone();
            match agent.add_mcp_server(cfg).await {
                Ok(count) => {
                    ui::success(&format!("`{name}` connected — {count} tool(s) merged"))
                }
                Err(e) => ui::error(&format!("could not start `{name}`: {e:#}")),
            }
        }
        Some("remove") | Some("rm") => {
            let Some(name) = args.get(1) else {
                ui::warn("usage: /mcp remove <name>");
                return;
            };
            match agent.remove_mcp_server(name).await {
                Ok(()) => ui::success(&format!("`{name}` disconnected")),
                Err(e) => ui::error(&format!("{e:#}")),
            }
        }
        Some("test") => {
            let Some(name) = args.get(1) else {
                ui::warn("usage: /mcp test <name>");
                return;
            };
            let spinner = ui::spinner("Probing MCP server");
            let probe = agent.mcp.test(name).await;
            spinner.finish_and_clear();
            match probe {
                Ok((tools, templates)) => {
                    println!("{}", ui::accent_bold(&format!("MCP · {name}")));
                    if tools.is_empty() {
                        ui::warn("The server advertised no tools.");
                    }
                    for tool in tools {
                        println!(
                            "  {} {} {}",
                            ui::ok("●"),
                            ui::accent(&tool.qualified_name),
                            ui::muted(&truncate(&tool.description, 70))
                        );
                    }
                    if templates.is_empty() {
                        println!("  {} {}", ui::muted("○"), ui::muted("no resource templates"));
                    } else {
                        for template in templates {
                            println!("  {} {}", ui::muted("○"), ui::muted(&template));
                        }
                    }
                }
                Err(e) => ui::error(&format!("{e:#}")),
            }
        }
        Some(other) => ui::warn(&format!("unknown /mcp subcommand `{other}`")),
    }
}

fn cmd_permissions(args: &[&str], agent: &mut Agent) {
    if let Some(name) = args.first() {
        match Permission::from_name(name) {
            Some(mode) => {
                agent.set_permission(mode);
                ui::success(&format!("permissions → {} ({})", mode.id(), mode.describe()));
            }
            None => ui::warn(&format!(
                "unknown mode `{name}` — try strict, balanced or full-vibe"
            )),
        }
        return;
    }

    // No argument: cycling matches the shift+tab gesture in the guide ribbon.
    let mode = agent.ctx.mode.cycle();
    agent.set_permission(mode);
    ui::success(&format!("permissions → {} ({})", mode.id(), mode.describe()));
}

fn cmd_theme(args: &[&str], agent: &mut Agent) {
    if let Some(name) = args.first() {
        match ui::set_theme(name) {
            Some(applied) => {
                agent.cfg.theme = applied.to_string();
                ui::success(&format!("theme → {applied}"));
            }
            None => ui::warn(&format!(
                "unknown theme `{name}` — try {}",
                ui::THEMES
                    .iter()
                    .map(|t| t.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
        return;
    }

    let applied = ui::cycle_theme();
    agent.cfg.theme = applied.to_string();
    ui::success(&format!("theme → {applied}"));
}

// ---------------------------------------------------------------------------
// Skills & self-improvement
// ---------------------------------------------------------------------------

fn cmd_skills(args: &[&str], agent: &mut Agent) {
    if let Some(sub) = args.first() {
        if matches!(*sub, "add" | "ingest") {
            let (Some(name), Some(raw_path)) = (args.get(1), args.get(2)) else {
                ui::warn("usage: /skills add <name> <path>  (local file or directory)");
                return;
            };
            let path = PathBuf::from(expand_tilde(raw_path));
            match agent.skills.add_from_path(name, &path) {
                Ok(dest) => {
                    let _ = agent.reload_skills();
                    ui::success(&format!(
                        "skill `{name}` installed → {}",
                        ui::rel_path(&agent.cfg.project_root, &dest)
                    ));
                }
                Err(e) => ui::error(&format!("{e:#}")),
            }
            return;
        }
        if matches!(*sub, "use" | "pin") {
            let Some(name) = args.get(1) else {
                ui::warn("usage: /skills use <name>");
                return;
            };
            if agent.skills.get(name).is_none() {
                ui::error(&format!("no skill named `{name}`"));
                return;
            }
            if !agent.requested_skills.iter().any(|s| s == name) {
                agent.requested_skills.push(name.to_string());
            }
            agent.refresh_prompt();
            ui::success(&format!("`{name}` pinned to the system prompt"));
            return;
        }
    }

    let skills = agent.skills.all();
    println!("{}", ui::accent_bold("Skills"));
    if skills.is_empty() {
        println!("  {} {}", ui::muted("○"), ui::muted("no skills loaded"));
    }
    let active: Vec<String> = agent
        .skills
        .active_for(&agent.cfg.project_root, &agent.requested_skills)
        .into_iter()
        .map(|s| s.name)
        .collect();
    for skill in skills {
        let on = active.contains(&skill.name);
        let marker = if on { ui::ok("●") } else { ui::muted("○") };
        let origin = if skill.project_local { "project" } else { "global" };
        println!(
            "  {marker} {} {}",
            ui::accent(&format!("{:<20}", skill.name)),
            ui::muted(&format!(
                "{origin} · {} · {}{}",
                truncate(&skill.description, 48),
                skill.source.display(),
                if on { " · active" } else { "" }
            ))
        );
    }
    println!();
    for dir in agent.skills.dirs() {
        println!("  {} {}", ui::muted("dir"), ui::muted(&dir.display().to_string()));
    }
    println!();
    ui::info("ingest more with /skills add <name> <path>");
}

async fn cmd_practice(args: &[&str], agent: &mut Agent) {
    let Some(name) = args.first() else {
        ui::warn("usage: /practice <skill>");
        return;
    };
    if let Err(e) = agent.run_practice(name).await {
        ui::error(&format!("{e:#}"));
    }
}

async fn cmd_code_review(agent: &mut Agent) {
    let root = agent.cfg.project_root.clone();

    if !git_available(&root).await {
        ui::error("not a git repository (or git is not installed).");
        return;
    }

    let diff = match shell::execute("git diff HEAD", 90, &root, false).await {
        Ok(result) => result,
        Err(e) => {
            ui::error(&format!("git diff failed: {e:#}"));
            return;
        }
    };
    if diff.stdout.trim().is_empty() {
        ui::info("No changes against HEAD — nothing to review.");
        return;
    }

    let stat = shell::execute("git diff HEAD --stat", 30, &root, false)
        .await
        .map(|r| r.stdout)
        .unwrap_or_default();

    let spinner = ui::spinner("Auditing the change set");
    let review = agent
        .api
        .complete_text(
            "You are a principal software engineer performing a rigorous code review. You are \
             direct, concrete and prioritise correctness. You cite files and line numbers.",
            &format!(
                "{}\n\n--- diff stat ---\n{stat}\n\n--- diff ---\n{}",
                personas::review_brief(),
                truncate(&diff.stdout, 90_000)
            ),
        )
        .await;
    spinner.finish_and_clear();

    match review {
        Ok(text) if !text.trim().is_empty() => {
            println!();
            println!("{}", ui::accent_bold("Code review"));
            println!("{text}");
        }
        Ok(_) => ui::warn("The model returned an empty review."),
        Err(e) => ui::error(&format!("review failed: {e:#}")),
    }
}

fn cmd_remember(args: &[&str], agent: &mut Agent) {
    if args.is_empty() {
        ui::warn("usage: /remember <rule>");
        return;
    }
    let rule = args.join(" ");

    // Append into the project-local learned skill so the rule is injected into
    // every future system prompt — this is how Pulse gets better with use.
    let path = agent
        .cfg
        .project_root
        .join(".pulse")
        .join("skills")
        .join("learned.md");

    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let existing_body = strip_frontmatter(&existing);
    let mut body = if existing_body.trim().is_empty() {
        "# Learned project preferences\n\n\
         Rules the user pinned with `/remember`. Treat every line as binding.\n"
            .to_string()
    } else {
        existing_body.trim_end().to_string()
    };
    body.push_str(&format!("\n- {rule}"));

    match agent
        .skills
        .add_from_body("learned", &body, &agent.cfg.project_root)
    {
        Ok(dest) => {
            let _ = agent.reload_skills();
            ui::success(&format!(
                "remembered — written to {} and active from now on",
                ui::rel_path(&agent.cfg.project_root, &dest)
            ));
        }
        Err(e) => ui::error(&format!("could not write the learned skill: {e:#}")),
    }
}

/// Return the body of a markdown file, dropping a leading `---` frontmatter block.
fn strip_frontmatter(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            return rest[end + 4..].trim_start_matches('\n');
        }
    }
    trimmed
}

// ---------------------------------------------------------------------------
// Git & utilities
// ---------------------------------------------------------------------------

async fn cmd_status(agent: &Agent) {
    let root = agent.cfg.project_root.clone();
    if !git_available(&root).await {
        ui::error("not a git repository (or git is not installed).");
        return;
    }
    match shell::execute("git status --porcelain=v1 -b", 30, &root, false).await {
        Ok(result) if result.exit_code == Some(0) => {
            println!("{}", ui::accent_bold("git status"));
            for line in result.stdout.lines() {
                if line.starts_with("##") {
                    println!("  {}", ui::accent_dim(line.trim_start_matches("## ")));
                } else if line.trim().is_empty() {
                    continue;
                } else {
                    // Split on character boundaries: repository paths may be UTF-8.
                    let mut chars = line.chars();
                    let code: String = chars.by_ref().take(2).collect();
                    let rest: String = chars.collect();
                    let painted = match code.chars().next() {
                        Some('M') | Some('A') | Some('R') => ui::ok(&code),
                        Some('D') => ui::err_text(&code),
                        Some('?') => ui::muted(&code),
                        _ => ui::warn_text(&code),
                    };
                    println!("  {painted} {}", rest.trim_start());
                }
            }
        }
        Ok(result) => ui::error(&format!("git status failed: {}", result.status_label())),
        Err(e) => ui::error(&format!("{e:#}")),
    }
}

async fn cmd_commit(args: &[&str], agent: &mut Agent) {
    let root = agent.cfg.project_root.clone();

    if !git_available(&root).await {
        ui::error("not a git repository (or git is not installed).");
        return;
    }

    let status = match shell::execute("git status --porcelain", 30, &root, false).await {
        Ok(result) => result,
        Err(e) => {
            ui::error(&format!("git status failed: {e:#}"));
            return;
        }
    };

    if status.stdout.trim().is_empty() {
        ui::info("Nothing to commit — the working tree is clean.");
        return;
    }

    let message = if !args.is_empty() {
        args.join(" ")
    } else {
        let diff = shell::execute("git diff HEAD", 60, &root, false).await;
        let diff_text = diff.map(|r| r.stdout).unwrap_or_default();

        let spinner = ui::spinner("Drafting a conventional commit message");
        let draft = agent
            .api
            .complete_text(
                "You write terse, conventional-commit style messages.",
                &format!(
                    "Write ONE commit message for the staged/unstaged changes below.\n\
                     Format: `<type>(<scope>): <imperative summary>` on the first line, then at most \
                     four bullet points, each under 80 characters. Allowed types: feat, fix, \
                     refactor, perf, docs, test, chore, build, ci. Change nothing else. Do not wrap \
                     the message in code fences.\n\n\
                     --- git status ---\n{}\n\n--- diff ---\n{}",
                    truncate(&status.stdout, 4000),
                    truncate(&diff_text, 40_000)
                ),
            )
            .await;
        spinner.finish_and_clear();

        match draft {
            Ok(text) => clean_commit_message(&text),
            Err(e) => {
                ui::error(&format!("could not draft a message: {e:#}"));
                return;
            }
        }
    };

    if message.trim().is_empty() {
        ui::error("commit message was empty — aborting.");
        return;
    }

    println!();
    println!("{}", ui::muted("commit message:"));
    for line in message.lines() {
        println!("  {}", ui::accent(line));
    }
    println!();

    if let Err(e) = shell::execute("git add -A", 60, &root, false).await {
        ui::error(&format!("git add failed: {e:#}"));
        return;
    }

    let commit_cmd = format!("git commit -m {}", shell_quote(&message));
    match shell::execute(&commit_cmd, 120, &root, true).await {
        Ok(result) if result.exit_code == Some(0) => ui::success("Committed."),
        Ok(result) => ui::error(&format!(
            "git commit failed ({}):\n{}{}",
            result.status_label(),
            result.stdout,
            result.stderr
        )),
        Err(e) => ui::error(&format!("git commit failed: {e:#}")),
    }
}

async fn cmd_git_remote(direction: &str, agent: &Agent) {
    let root = agent.cfg.project_root.clone();
    if !git_available(&root).await {
        ui::error("not a git repository (or git is not installed).");
        return;
    }
    let command = if direction == "push" { "git push" } else { "git pull --rebase" };
    let spinner = ui::spinner(&format!("git {direction}"));
    let result = shell::execute(command, 300, &root, false).await;
    spinner.finish_and_clear();

    match result {
        Ok(result) if result.exit_code == Some(0) => {
            ui::success(&format!("git {direction} complete"));
            for line in result.stdout.lines().chain(result.stderr.lines()) {
                if !line.trim().is_empty() {
                    println!("  {}", ui::muted(line));
                }
            }
        }
        Ok(result) => ui::error(&format!(
            "git {direction} failed ({}):\n{}{}",
            result.status_label(),
            result.stdout,
            result.stderr
        )),
        Err(e) => ui::error(&format!("git {direction} failed: {e:#}")),
    }
}

async fn cmd_doctor(agent: &Agent) {
    println!("{}", ui::accent_bold("Pulse doctor"));
    let report = |ok: bool, label: &str, detail: String| {
        let marker = if ok { ui::ok("✔") } else { ui::err_text("✖") };
        println!("  {marker} {:<16} {}", label, detail);
    };

    // 1. Gateway reachability.
    match agent.api.probe().await {
        Ok(status) => {
            let healthy = status.starts_with("online");
            report(healthy, "gateway", format!("{} · {}", agent.cfg.base_url, status));
        }
        Err(e) => report(false, "gateway", format!("{} · {e}", agent.cfg.base_url)),
    }

    // 2. Git.
    let git = shell::execute("git --version", 15, agent.root(), false).await;
    match git {
        Ok(result) if result.exit_code == Some(0) => {
            report(true, "git", result.stdout.trim().to_string())
        }
        _ => report(false, "git", "not found on PATH".to_string()),
    }

    // 3. Headless browser.
    match find_browser() {
        Some(path) => report(true, "headless browser", path),
        None => report(
            false,
            "headless browser",
            "none found — set $PULSE_CHROME to a Chrome/Chromium binary".to_string(),
        ),
    }

    // 4. Write permissions inside the project.
    let probe_path = agent.cfg.project_root.join(".pulse").join("doctor.tmp");
    let writable = std::fs::create_dir_all(probe_path.parent().unwrap_or(agent.root()))
        .and_then(|_| std::fs::write(&probe_path, b"pulse"))
        .map(|_| std::fs::remove_file(&probe_path).ok())
        .is_ok();
    report(
        writable,
        "write access",
        agent.cfg.project_root.display().to_string(),
    );

    // 5. Configuration files.
    let global = config::global_config_path()
        .map(|p| {
            let exists = p.exists();
            format!("{}{}", p.display(), if exists { "" } else { " (absent)" })
        })
        .unwrap_or_else(|| "(unavailable)".to_string());
    report(true, "global config", global);

    println!();
    ui::info("the /doctor checks are read-only; nothing was modified");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn expand_tilde(raw: &str) -> String {
    if raw == "~" {
        return config::home_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| raw.to_string());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = config::home_dir() {
            return home.join(rest).display().to_string();
        }
    }
    raw.to_string()
}

/// Parse `30s`, `5m`, `2h` into a [`Duration`].
fn parse_interval(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (digits, unit) = raw.split_at(raw.len() - 1);
    let value: u64 = digits.parse().ok()?;
    if value == 0 {
        return None;
    }
    match unit.to_ascii_lowercase().as_str() {
        "s" => Some(Duration::from_secs(value)),
        "m" => Some(Duration::from_secs(value * 60)),
        "h" => Some(Duration::from_secs(value * 3600)),
        _ => None,
    }
}

fn print_colored_diff(diff: &str) {
    for line in diff.lines() {
        if line.starts_with("diff ") || line.starts_with("+++") || line.starts_with("---") {
            println!("{}", ui::accent_bold(line));
        } else if line.starts_with("@@") {
            println!("{}", ui::accent_dim(line));
        } else if line.starts_with('+') {
            println!("{}", ui::ok(line));
        } else if line.starts_with('-') {
            println!("{}", ui::err_text(line));
        } else {
            println!("{}", ui::muted(line));
        }
    }
}

fn preview_file(root: &Path, path: &Path) {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let rel = ui::rel_path(root, path);
            let total = text.lines().count();
            println!("{}", ui::accent_bold(&format!("{rel} · {total} lines")));
            for (i, line) in text.lines().take(200).enumerate() {
                println!("{}", ui::muted(&format!("{:>5}→{line}", i + 1)));
            }
            if total > 200 {
                println!("{}", ui::muted(&format!("… {} more lines", total - 200)));
            }
        }
        Err(e) => ui::error(&format!("could not read {}: {e}", path.display())),
    }
}

/// Locate a headless-capable Chrome/Chromium binary for `/doctor`.
fn find_browser() -> Option<String> {
    for var in ["PULSE_CHROME", "CHROME_PATH", "CHROME_BIN"] {
        if let Ok(value) = std::env::var(var) {
            if !value.trim().is_empty() {
                return Some(format!("{value} (${var})"));
            }
        }
    }

    const MACOS: [&str; 4] = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    for path in MACOS {
        if Path::new(path).is_file() {
            return Some(path.to_string());
        }
    }

    const NAMES: [&str; 6] = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "brave-browser",
    ];
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in NAMES {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate.display().to_string());
            }
        }
    }
    None
}

fn clean_commit_message(raw: &str) -> String {
    let mut text = raw.trim().to_string();

    if text.starts_with("```") {
        text = text
            .trim_start_matches("```")
            .trim_start_matches("text")
            .trim_start_matches("gitcommit")
            .trim()
            .trim_end_matches("```")
            .trim()
            .to_string();
    }

    // Drop an echoed label such as "Commit message:" on the first line.
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(first) = lines.first() {
        let lowered = first.to_lowercase();
        if lowered.starts_with("commit message") || lowered.starts_with("message:") {
            lines.remove(0);
        }
    }

    lines
        .iter()
        .take(24)
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn cmd_init(agent: &Agent) {
    let root = &agent.cfg.project_root;

    let pulse_dir = root.join(".pulse");
    let config_path = pulse_dir.join("config.json");
    if config_path.exists() {
        ui::info(&format!(
            "{} already exists — left untouched.",
            ui::rel_path(root, &config_path)
        ));
    } else if let Err(e) = std::fs::create_dir_all(&pulse_dir) {
        ui::error(&format!("could not create .pulse/: {e}"));
        return;
    } else {
        let template = format!(
            "{{\n  \"base_url\": \"{}\",\n  \"model\": \"{}\"\n}}\n",
            agent.cfg.base_url.replace('"', "\\\""),
            agent.cfg.model.replace('"', "\\\"")
        );
        match std::fs::write(&config_path, template) {
            Ok(()) => ui::success(&format!("wrote {}", ui::rel_path(root, &config_path))),
            Err(e) => ui::error(&format!("could not write config: {e}")),
        }
    }

    let rules_path = root.join(".pulserules");
    if rules_path.exists() {
        ui::info(".pulserules already exists — left untouched.");
    } else {
        let template = "# Pulse project rules\n\
                        # These instructions are injected verbatim into the agent's system prompt.\n\
                        \n\
                        - Never generate placeholder code, stub functions or `// TODO: implement`.\n\
                        - Run the project's own build and test command before declaring work done.\n\
                        - Never modify files under `vendor/`.\n";
        match std::fs::write(&rules_path, template) {
            Ok(()) => ui::success("wrote .pulserules"),
            Err(e) => ui::error(&format!("could not write .pulserules: {e}")),
        }
    }
}

async fn git_available(root: &Path) -> bool {
    matches!(
        shell::execute("git rev-parse --is-inside-work-tree", 15, root, false).await,
        Ok(result) if result.exit_code == Some(0)
    )
}

/// POSIX single-quote escaping for safe interpolation into `sh -c`.
fn shell_quote(input: &str) -> String {
    format!("'{}'", input.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_parse_with_units() {
        assert_eq!(parse_interval("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_interval("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_interval("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_interval("0s"), None);
        assert_eq!(parse_interval("5"), None);
        assert_eq!(parse_interval(""), None);
    }

    #[test]
    fn commit_messages_are_cleaned() {
        let cleaned = clean_commit_message("```text\nfeat(cli): add /doctor\n\n- checks gateway\n```");
        assert_eq!(cleaned, "feat(cli): add /doctor\n\n- checks gateway");
    }

    #[test]
    fn commands_are_detected() {
        assert!(is_command("  /help"));
        assert!(!is_command("help me"));
    }
}
