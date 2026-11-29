//! # Pulse — autonomous agent orchestration
//!
//! The agent owns the conversation, the tool catalogue and the
//! *reason → stream → tool-call → observe* loop. It keeps looping autonomously
//! (up to [`MAX_ITERATIONS`] steps) until the model stops requesting tools,
//! retries transport failures, merges MCP tools into the catalogue at runtime,
//! and injects active skills into the system prompt.
//!
//! Sub-modules:
//! * [`context`] — transcript, token accounting and compaction.
//! * [`personas`] — base brief plus the specialist sub-agent directives.

pub mod context;
pub mod personas;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::future::join_all;
use serde_json::Value;

use crate::api::{
    estimate_tokens, parse_tool_arguments, truncate, ApiClient, FunctionCall, Message, StreamEvent,
    ToolCall, ToolDefinition, Usage,
};
use crate::config::{AppConfig, ModelProfile};
use crate::mcp::{McpManager, McpServerConfig};
use crate::memory::{MemoryStore, UserProfile};
use crate::session::{self, SessionSnapshot};
use crate::skills::SkillLoader;
use crate::tools::{
    self, clamp_output, Permission, Snapshot, ToolContext, ToolOutcome, MAX_TOOL_OUTPUT,
};
use crate::ui;

pub use context::{usage_cost, Conversation, SessionStats};
pub use personas::Persona;

use personas::{COMPACTION_INSTRUCTION, COMPACTION_SYSTEM};

/// Hard ceiling on autonomous steps within a single user turn.
const MAX_ITERATIONS: usize = 40;
/// Total request attempts, including the initial request.
const MAX_API_ATTEMPTS: usize = 3;
/// Default subprocess timeout handed to [`ToolContext`].
const DEFAULT_TOOL_TIMEOUT: u64 = 120;

fn retry_backoff(attempt: usize) -> Duration {
    Duration::from_millis(400 * 2u64.saturating_pow(attempt.saturating_sub(1) as u32))
}

async fn wait_for_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn is_memory_tool(name: &str) -> bool {
    matches!(name, "save_user_memory" | "forget_user_memory")
}

/// Tool call accumulated across streaming deltas.
#[derive(Debug, Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

/// A recurring automation registered with `/schedule`.
#[derive(Debug, Clone)]
pub struct ScheduledTask {
    /// Human-readable label.
    pub label: String,
    /// Prompt re-submitted to the agent when the timer fires.
    pub prompt: String,
    /// Delay between runs.
    pub interval: Duration,
    /// Instant at which it should next fire.
    pub next_fire: Instant,
}

impl ScheduledTask {
    /// Seconds until this task next fires.
    pub fn due_in(&self) -> f64 {
        self.next_fire
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
    }
}

/// The autonomous agent runtime.
pub struct Agent {
    /// Resolved configuration.
    pub cfg: AppConfig,
    /// Router transport.
    pub api: ApiClient,
    /// Sandbox + permission state shared with every tool.
    pub ctx: ToolContext,
    /// Conversation transcript and token accounting.
    pub conv: Conversation,
    /// Session counters.
    pub stats: SessionStats,
    /// Native tool catalogue, kept in sync with MCP discoveries.
    pub tools: Vec<ToolDefinition>,
    /// Discovered skills.
    pub skills: SkillLoader,
    /// Connected MCP servers.
    pub mcp: McpManager,
    /// Active sub-agent persona.
    pub persona: Persona,
    /// Blueprint-first mode (`/planning`).
    pub plan_mode: bool,
    /// Skill names pinned by the user via `/skills`.
    pub requested_skills: Vec<String>,
    /// Label used when saving the session transcript (`/rename`).
    pub session_name: String,
    /// Recurring automations (`/schedule`).
    pub schedule: Vec<ScheduledTask>,
    /// Files created, edited or deleted this session (`/artifact`).
    pub touched: Vec<PathBuf>,
    /// Persistent JSONL session identifier.
    pub session_id: String,
    /// Dynamic markdown slash-command templates.
    custom_commands: BTreeMap<String, String>,
    /// Local-only user profile, habits and durable facts.
    pub memory: MemoryStore,
    memory_context: String,
    /// Nickname of an active user-defined provider profile.
    pub active_profile: Option<String>,
    /// Suppress interactive decoration and stream only the final response.
    pub print_mode: bool,
    /// Pending clarifying question to render above the prompt.
    pub pending_question: Option<String>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    session_opening_recorded: bool,
}

impl Agent {
    /// Build the runtime: seed and load skills, resolve the persona, and
    /// assemble the initial tool catalogue.
    pub fn new(
        cfg: AppConfig,
        api: ApiClient,
        cancel: Arc<AtomicBool>,
        dry_run: bool,
    ) -> Result<Self> {
        let mut ctx = ToolContext::new(
            cfg.project_root.clone(),
            if cfg.vibe {
                Permission::FullVibe
            } else {
                Permission::Balanced
            },
            DEFAULT_TOOL_TIMEOUT,
        );
        ctx.cancel = Arc::clone(&cancel);
        ctx.max_read_bytes = cfg.max_read_bytes;
        ctx.dry_run = dry_run;

        let mut skills = SkillLoader::new();
        if !dry_run {
            // Seeding is best-effort: a read-only home directory must not stop boot.
            let _ = skills.seed_defaults();
        }
        let _ = skills.load(&cfg.project_root);

        let persona = Persona::General;
        let memory = MemoryStore::open()?;
        let memory_context = memory.personalized_context()?;
        let rendered = skills.render_prompt(&cfg.project_root, &[]);
        let conv = Conversation::new(personas::build_system_prompt(
            persona,
            &cfg,
            &rendered,
            false,
            &memory_context,
        ));
        let custom_commands = load_custom_commands(&cfg.project_root)?;

        Ok(Self {
            cfg,
            api,
            ctx,
            conv,
            stats: SessionStats::default(),
            tools: tools::tool_definitions(),
            skills,
            mcp: McpManager::new(),
            persona,
            plan_mode: false,
            requested_skills: Vec::new(),
            session_name: "session".to_string(),
            schedule: Vec::new(),
            touched: Vec::new(),
            session_id: session::new_session_id(),
            custom_commands,
            memory,
            memory_context,
            active_profile: None,
            print_mode: false,
            pending_question: None,
            cancel,
            started: Instant::now(),
            session_opening_recorded: false,
        })
    }

    // -- prompt & catalogue maintenance -------------------------------------

    /// Re-render the system prompt from the current persona, skills and mode.
    pub fn refresh_prompt(&mut self) {
        let rendered = self
            .skills
            .render_prompt(&self.cfg.project_root, &self.requested_skills);
        let prompt = personas::build_system_prompt(
            self.persona,
            &self.cfg,
            &rendered,
            self.plan_mode,
            &self.memory_context,
        );
        self.conv.set_system_prompt(prompt);
    }

    pub fn update_memory_profile(&mut self, profile: &UserProfile) -> Result<()> {
        self.memory.save_profile(profile)?;
        self.memory_context = self.memory.personalized_context()?;
        self.refresh_prompt();
        Ok(())
    }

    fn reload_memory_context(&mut self) -> Result<()> {
        self.memory_context = self.memory.personalized_context()?;
        self.refresh_prompt();
        Ok(())
    }

    pub fn refresh_memory(&mut self) -> Result<()> {
        self.reload_memory_context()
    }

    pub fn record_slash_command(&self, command: &str) -> Result<()> {
        self.memory.record_slash_command(command)
    }

    pub fn startup_greeting(&self) -> Result<Option<(String, String)>> {
        let profile = self.memory.load_profile()?;
        Ok(profile.preferred_name.map(|name| {
            (
                name,
                profile
                    .communication_style
                    .friendliness
                    .unwrap_or_else(|| "balanced-peer".to_string()),
            )
        }))
    }

    /// Merge MCP-discovered tools into the native catalogue.
    pub fn refresh_tools(&mut self) {
        let mut tools = tools::tool_definitions();
        tools.extend(self.mcp.to_tool_definitions());
        self.tools = tools;
    }

    /// Reload skills from disk and re-render the prompt.
    pub fn reload_skills(&mut self) -> Result<usize> {
        let count = self.skills.load(&self.cfg.project_root)?;
        self.refresh_prompt();
        Ok(count)
    }

    // -- accounting ---------------------------------------------------------

    /// Estimated session cost in USD.
    pub fn cost(&self) -> f64 {
        usage_cost(
            self.stats.prompt_tokens as u32,
            self.stats.completion_tokens as u32,
            self.cfg.price_in,
            self.cfg.price_out,
        )
    }

    fn active_model_display(&self) -> String {
        self.api
            .active_route()
            .map(|route| {
                if route.label == crate::config::LOCAL_GATEWAY_LABEL {
                    route.model
                } else {
                    format!(
                        "{} ({})",
                        route
                            .display_label
                            .unwrap_or_else(|| route.label.to_string()),
                        route.model
                    )
                }
            })
            .unwrap_or_else(|| self.cfg.model.clone())
    }

    pub fn print_usage_dashboard(&self) {
        let model = self.active_model_display();
        ui::print_usage_dashboard(
            &model,
            self.active_profile.as_deref(),
            self.stats.turns,
            self.stats.prompt_tokens,
            self.stats.completion_tokens,
            self.cost(),
            (self.context_weight() / 4) as u64,
            context::context_window_for_model(&self.cfg.model) as u64,
            &self.api.rate_limits(),
        );
    }

    /// Approximate context weight in bytes (≈ tokens × 4).
    pub fn context_weight(&self) -> usize {
        self.conv.weight_bytes()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn restore_session(&mut self, snapshot: SessionSnapshot) -> Result<()> {
        self.cfg.project_root = snapshot.cwd.clone();
        self.ctx.project_root = snapshot.cwd;
        self.skills.load(&self.cfg.project_root)?;
        self.custom_commands = load_custom_commands(&self.cfg.project_root)?;
        self.refresh_prompt();
        self.conv.restore(snapshot.messages);
        self.session_id = snapshot.session_id;
        self.stats.turns = snapshot.turns;
        self.stats.prompt_tokens = snapshot.prompt_tokens;
        self.stats.completion_tokens = snapshot.completion_tokens;
        Ok(())
    }

    pub fn custom_command(&self, name: &str, arguments: &str) -> Option<String> {
        self.custom_commands
            .get(name)
            .map(|template| template.replace("$ARGUMENTS", arguments))
    }

    pub fn custom_command_names(&self) -> Vec<String> {
        self.custom_commands.keys().cloned().collect()
    }

    pub fn refresh_custom_commands(&mut self) -> Result<usize> {
        self.custom_commands = load_custom_commands(&self.cfg.project_root)?;
        Ok(self.custom_commands.len())
    }

    pub async fn load_mcp_config(&mut self) -> Result<()> {
        if self.ctx.dry_run {
            if !self.ctx.quiet {
                ui::print_hint("dry run · configured MCP servers were not started");
            }
            return Ok(());
        }
        let mut configs = BTreeMap::new();
        if let Some(global) = crate::config::config_dir().map(|dir| dir.join("mcp.json")) {
            read_mcp_configs(&global, &mut configs)?;
        }
        read_mcp_configs(&self.cfg.project_root.join(".pulse/mcp.json"), &mut configs)?;
        for (_, server) in configs {
            self.add_mcp_server(server).await?;
        }
        Ok(())
    }

    pub fn persist_session(&self) -> Result<()> {
        if self.ctx.dry_run {
            return Ok(());
        }
        session::append_snapshot(
            &self.session_id,
            &self.cfg.project_root,
            self.conv.messages(),
            self.stats.turns,
            self.stats.prompt_tokens,
            self.stats.completion_tokens,
        )?;
        Ok(())
    }

    pub fn set_print_mode(&mut self, enabled: bool) {
        self.print_mode = enabled;
        self.ctx.quiet = enabled;
    }

    pub fn tool_calls_since(&self, message_index: usize) -> Vec<Value> {
        self.conv
            .messages()
            .iter()
            .skip(message_index)
            .filter_map(|message| message.tool_calls.as_ref())
            .flatten()
            .map(|call| {
                serde_json::json!({
                    "id": call.id,
                    "name": call.function.name,
                    "arguments": serde_json::from_str::<Value>(&call.function.arguments)
                        .unwrap_or_else(|_| Value::String(call.function.arguments.clone()))
                })
            })
            .collect()
    }

    pub fn assistant_response_since(&self, message_index: usize) -> Option<&str> {
        self.conv
            .messages()
            .iter()
            .skip(message_index)
            .rev()
            .find(|message| message.role == "assistant")
            .and_then(|message| message.content.as_deref())
    }

    /// Whether the in-flight turn has been cancelled with Ctrl+C.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    // -- conversation management -------------------------------------------

    /// Drop all history but keep the system prompt (`/clear`, `/new`).
    pub fn clear_history(&mut self) {
        self.conv.clear_keeping_system();
    }

    /// Switch the active model on the fly (`/model`, `/config`).
    pub fn set_model(&mut self, model: impl Into<String>) {
        let model = model.into();
        self.cfg.model = model.clone();
        self.cfg.primary_model = model.clone();
        self.api.update_model(model);
        self.active_profile = None;
        self.refresh_prompt();
    }

    pub fn apply_model_profile(&mut self, profile: &ModelProfile) -> Result<()> {
        let route = self.cfg.provider_candidate_for_profile(profile)?;
        self.cfg.api_key = profile.api_key.clone();
        self.cfg.base_url = profile.base_url.trim_end_matches('/').to_string();
        self.cfg.model = profile.model.clone();
        self.cfg.auto_fallback = false;
        self.api.set_single_route(route);
        self.api.clear_rate_limits();
        self.active_profile = Some(profile.label.clone());
        self.refresh_prompt();
        Ok(())
    }

    /// Point the client at a new gateway (`/config`).
    pub fn set_base_url(&mut self, base_url: impl Into<String>) {
        let base_url = base_url.into();
        self.cfg.base_url = base_url.clone();
        self.cfg.primary_base_url = base_url.clone();
        self.cfg.auto_fallback = false;
        self.api.set_single_route(crate::config::CandidateProvider {
            label: crate::config::label_for_url(&base_url),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: self.cfg.api_key.clone(),
            api_keys: (!self.cfg.api_key.is_empty())
                .then_some(self.cfg.api_key.clone())
                .into_iter()
                .collect(),
            model: self.cfg.model.clone(),
            display_label: None,
            probe_timeout_ms: 800,
        });
    }

    /// Update the file-read ceiling (`/config`).
    pub fn set_max_read_bytes(&mut self, bytes: usize) {
        self.cfg.max_read_bytes = bytes;
        self.ctx.max_read_bytes = bytes;
    }

    /// Switch sub-agent persona (`/agents`).
    pub fn set_persona(&mut self, persona: Persona) {
        self.persona = persona;
        self.refresh_prompt();
    }

    /// Toggle plan-first mode (`/planning`).
    pub fn toggle_plan_mode(&mut self) -> bool {
        self.plan_mode = !self.plan_mode;
        self.ctx.planning_mode = self.plan_mode;
        self.ctx.set_mode(Permission::Strict);
        self.refresh_prompt();
        self.plan_mode
    }

    pub fn set_execution_mode(&mut self, mode: &str) -> bool {
        match mode.trim().to_ascii_lowercase().as_str() {
            "plan" | "planning" => {
                self.plan_mode = true;
                self.ctx.planning_mode = true;
                self.ctx.set_mode(Permission::Strict);
            }
            "edit" | "editing" => {
                self.plan_mode = false;
                self.ctx.planning_mode = false;
                self.ctx.set_mode(Permission::Balanced);
            }
            "yolo" | "auto" => {
                self.plan_mode = false;
                self.ctx.planning_mode = false;
                self.ctx.set_mode(Permission::FullVibe);
            }
            _ => return false,
        }
        self.cfg.vibe = self.ctx.auto_accept();
        self.refresh_prompt();
        true
    }

    pub fn execution_mode_label(&self) -> &'static str {
        if self.ctx.planning_mode {
            "[PLAN]"
        } else if self.ctx.auto_accept() {
            "[AUTO]"
        } else {
            "[EDIT]"
        }
    }

    /// Toggle auto-pilot. Returns the new state.
    pub fn toggle_vibe(&mut self) -> bool {
        self.ctx.planning_mode = false;
        self.plan_mode = false;
        let next = if self.ctx.auto_accept() {
            Permission::Balanced
        } else {
            Permission::FullVibe
        };
        self.ctx.set_mode(next);
        self.cfg.vibe = next == Permission::FullVibe;
        self.cfg.vibe
    }

    /// Set the permission mode explicitly (`/permissions`).
    pub fn set_permission(&mut self, mode: Permission) {
        self.ctx.planning_mode = false;
        self.plan_mode = false;
        self.ctx.set_mode(mode);
        self.cfg.vibe = mode == Permission::FullVibe;
    }

    /// Mount an extra directory into the sandbox (`/add-dir`).
    pub fn add_root(&mut self, root: PathBuf) -> bool {
        self.ctx.add_root(root)
    }

    /// Revert the most recent file mutation (`/undo`, `/rewind`).
    pub fn undo(&mut self) -> Result<String> {
        match self.ctx.snapshots.pop() {
            None => Ok("Nothing to undo — no file mutations recorded this session.".to_string()),
            Some(Snapshot::Created(path)) => {
                let rel = ui::rel_path(&self.cfg.project_root, &path);
                if path.exists() {
                    std::fs::remove_file(&path)?;
                    Ok(format!("Removed `{rel}` (undo of creation)."))
                } else {
                    Ok(format!("`{rel}` was already gone."))
                }
            }
            Some(Snapshot::Modified { path, previous }) => {
                let rel = ui::rel_path(&self.cfg.project_root, &path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&path, previous)?;
                Ok(format!("Restored `{rel}` to its previous contents."))
            }
        }
    }

    // -- scheduling ---------------------------------------------------------

    /// Register a recurring automation (`/schedule`).
    pub fn add_schedule(&mut self, interval: Duration, prompt: String) -> String {
        let label = truncate(&prompt, 48);
        let entry = ScheduledTask {
            label: label.clone(),
            prompt,
            interval,
            next_fire: Instant::now() + interval,
        };
        self.schedule.push(entry);
        label
    }

    /// Cancel a recurring automation by index.
    pub fn cancel_schedule(&mut self, index: usize) -> bool {
        if index < self.schedule.len() {
            self.schedule.remove(index);
            true
        } else {
            false
        }
    }

    /// Every automation whose timer has elapsed, re-armed for the next run.
    pub fn take_due(&mut self) -> Vec<ScheduledTask> {
        let now = Instant::now();
        let mut due = Vec::new();
        for task in self.schedule.iter_mut() {
            if task.next_fire <= now {
                task.next_fire = now + task.interval;
                due.push(task.clone());
            }
        }
        due
    }

    // -- sessions -----------------------------------------------------------

    /// Persist the transcript to `<project>/.pulse/sessions/<name>.md`.
    pub fn save_session(&self, name: &str) -> Result<PathBuf> {
        let dir = self.cfg.project_root.join(".pulse").join("sessions");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.md", sanitize(name)));
        std::fs::write(&path, self.conv.as_markdown())?;
        Ok(path)
    }

    // -- main loop ----------------------------------------------------------

    /// Execute one full user turn, including every autonomous follow-up step.
    pub async fn run_turn(&mut self, input: &str) -> Result<()> {
        if !self.ctx.cancel_listener_active.load(Ordering::SeqCst) {
            self.cancel.store(false, Ordering::SeqCst);
        }
        self.ctx.diffs_shown_this_turn = 0;
        self.pending_question = None;
        let message_start = self.conv.len();
        let is_session_opening = !self.session_opening_recorded;
        self.session_opening_recorded = true;
        self.conv.push(Message::user(input));
        self.stats.turns += 1;

        let turn_started = Instant::now();
        let mut turn_usage = Usage::default();
        let mut iterations = 0usize;
        let mut workflow_steps = Vec::new();

        loop {
            if self.is_cancelled() {
                if !self.print_mode {
                    ui::warn("Turn cancelled by user.");
                }
                break;
            }

            iterations += 1;
            if iterations > MAX_ITERATIONS {
                if !self.print_mode {
                    ui::warn(&format!(
                        "Halting after {MAX_ITERATIONS} autonomous steps to avoid a runaway loop."
                    ));
                }
                break;
            }

            let (assistant, usage) = match self.stream_assistant().await {
                Ok(result) => result,
                Err(error) => {
                    if self.is_cancelled() {
                        break;
                    }
                    self.persist_session()?;
                    let summary = self
                        .assistant_response_since(message_start)
                        .unwrap_or_default()
                        .to_string();
                    self.memory.record_turn(
                        &self.cfg.project_root,
                        &ui::detect_stack(&self.cfg.project_root),
                        input,
                        self.execution_mode_label(),
                        &summary,
                        is_session_opening,
                    )?;
                    self.memory.record_workflow(&workflow_steps)?;
                    return Err(error);
                }
            };
            turn_usage.merge(usage);

            let calls = assistant.tool_calls.clone().unwrap_or_default();
            let had_text = assistant
                .content
                .as_deref()
                .map(|c| !c.trim().is_empty())
                .unwrap_or(false);
            let assistant_text = assistant.content.clone();
            self.conv.push(assistant);

            if calls.is_empty() {
                if !had_text && !self.print_mode {
                    ui::warn(
                        "The model returned an empty response. Try rephrasing, or check the router.",
                    );
                }
                if let Some(ref text) = assistant_text {
                    self.pending_question = extract_clarifying_question(text);
                }
                break;
            }

            // Independent read-only tools are fanned out across the blocking
            // pool, so a multi-file inspection costs one round-trip instead of
            // N. Mutations, shell commands and MCP calls keep their issued
            // order, because side effects must stay deterministic.
            if calls.len() > 1 && calls.iter().all(|c| self.read_only_call(c)) {
                workflow_steps.extend(calls.iter().map(|call| call.function.name.clone()));
                self.run_reads_concurrently(calls).await?;
            } else {
                for call in calls {
                    if self.is_cancelled() {
                        break;
                    }
                    let args = parse_tool_arguments(&call.function.arguments);
                    workflow_steps.push(call.function.name.clone());
                    self.record_artifact(&call.function.name, &args);
                    let outcome = self.execute_tool(&call.function.name, args).await;
                    if !self.print_mode && !is_memory_tool(&call.function.name) {
                        ui::emit_tool_footer(outcome.ok, &outcome.summary);
                    }
                    self.conv
                        .push(Message::tool_result(call.id.clone(), outcome.content));
                }
            }
        }

        self.persist_session()?;
        let summary = self
            .assistant_response_since(message_start)
            .unwrap_or_default()
            .to_string();
        self.memory.record_turn(
            &self.cfg.project_root,
            &ui::detect_stack(&self.cfg.project_root),
            input,
            self.execution_mode_label(),
            &summary,
            is_session_opening,
        )?;
        self.memory.record_workflow(&workflow_steps)?;
        if self.is_cancelled() && !self.print_mode {
            ui::info("[Interrupted by user (Esc)]");
        }
        if !self.print_mode {
            println!();
            ui::print_turn_footer(
                turn_started.elapsed(),
                turn_usage.prompt_tokens,
                turn_usage.completion_tokens,
                usage_cost(
                    turn_usage.prompt_tokens,
                    turn_usage.completion_tokens,
                    self.cfg.price_in,
                    self.cfg.price_out,
                ),
                &self.active_model_display(),
            );
            println!();
        }
        Ok(())
    }

    /// Whether a tool call is a native, side-effect-free read that can run
    /// concurrently with its siblings in the same assistant turn.
    fn read_only_call(&self, call: &ToolCall) -> bool {
        !self.mcp.is_mcp_tool(&call.function.name) && tools::is_read_only(&call.function.name)
    }

    /// Fan a batch of read-only native tools out across the blocking pool and
    /// record each result back into the transcript in the model's call order.
    ///
    /// The tools are pure blocking `std::fs` work, so parking them on worker
    /// threads keeps the single-threaded runtime free and lets the reads
    /// overlap instead of serialising.
    async fn run_reads_concurrently(&mut self, calls: Vec<ToolCall>) -> Result<()> {
        let spinner = if self.print_mode {
            indicatif::ProgressBar::hidden()
        } else {
            let msg = if calls.len() == 1 {
                let args = parse_tool_arguments(&calls[0].function.arguments);
                ui::tool_status(&calls[0].function.name, &args)
            } else {
                format!("Reading {} files concurrently...", calls.len())
            };
            ui::spinner(&msg)
        };

        let mut jobs = Vec::with_capacity(calls.len());
        for call in &calls {
            let args = parse_tool_arguments(&call.function.arguments);
            let name = call.function.name.clone();
            let mut ctx = self.ctx.read_view();
            let job = tokio::task::spawn_blocking(move || {
                tools::dispatch_read(&name, args, &mut ctx)
                    .unwrap_or_else(|| ToolOutcome::failure("failed", "tool is not read-only"))
            });
            jobs.push(job);
        }

        let outcomes = join_all(jobs.into_iter().map(|job| async move {
            job.await.unwrap_or_else(|e| {
                ToolOutcome::failure("failed", format!("tool task panicked: {e}"))
            })
        }))
        .await;
        spinner.finish_and_clear();

        for (call, outcome) in calls.iter().zip(outcomes) {
            if !self.print_mode {
                ui::emit_tool_footer(outcome.ok, &outcome.summary);
            }
            self.conv
                .push(Message::tool_result(call.id.clone(), outcome.content));
        }
        Ok(())
    }

    /// One-off question answered in isolation (`/ask`) — history is untouched.
    pub async fn ask(&mut self, question: &str) -> Result<String> {
        let messages = vec![
            Message::system(
                "You are Pulse, a senior software engineer. Answer the question directly and \
                 concisely using only what is true of this project. If you need to inspect the \
                 code to answer accurately, say which files you would read instead of guessing.",
            ),
            Message::user(question),
        ];
        let (message, usage) = self.api.complete_chat(&messages, None).await?;
        self.stats.record(usage);
        Ok(message.content.unwrap_or_default())
    }

    /// Run a framing prompt as a normal (history-writing) turn.
    pub async fn run_framed(&mut self, framing: &str) -> Result<()> {
        self.run_turn(framing).await
    }

    /// Autonomous goal mode (`/goal`): keep editing and verifying until green.
    pub async fn run_goal(&mut self, goal: &str) -> Result<()> {
        if goal.trim().is_empty() {
            bail!("usage: /goal <description>");
        }
        let framing = format!(
            "Autonomous goal mode.\n\nGoal: {}\n\n\
             Work autonomously until the goal is met. Inspect the code first, make the edits, then \
             actually RUN the project's build and test commands and read their output. Fix every \
             failure you introduce and repeat until the build and tests pass. Do not stop to ask \
             questions unless you are genuinely blocked by missing information. When you are \
             finished, summarise the changes and list the exact commands you ran with their results.",
            goal.trim()
        );
        self.run_turn(&framing).await
    }

    /// Run a skill's practice framing (`/practice`).
    pub async fn run_practice(&mut self, skill_name: &str) -> Result<()> {
        let skill = self
            .skills
            .get(skill_name)
            .ok_or_else(|| anyhow!("no skill named `{skill_name}` — see /skills"))?
            .clone();
        let framing = personas::practice_brief(&skill.name, &skill.body);
        self.run_turn(&framing).await
    }

    /// Stream one assistant message, retrying transport failures.
    async fn stream_assistant(&mut self) -> Result<(Message, Usage)> {
        for attempt in 1..=MAX_API_ATTEMPTS {
            if self.is_cancelled() {
                return Err(anyhow!("request interrupted"));
            }
            match self.stream_once().await {
                Ok(v) => return Ok(v),
                Err(_) => {
                    if self.is_cancelled() {
                        return Err(anyhow!("request interrupted"));
                    }
                    if attempt == MAX_API_ATTEMPTS {
                        return Err(anyhow!(
                            "The language model request failed after {MAX_API_ATTEMPTS} attempts. \
                             Check your network connection or API settings and try again."
                        ));
                    }

                    let spinner = if self.print_mode {
                        indicatif::ProgressBar::hidden()
                    } else {
                        ui::spinner("Thinking...")
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(retry_backoff(attempt)) => {}
                        _ = wait_for_cancel(Arc::clone(&self.cancel)) => {
                            spinner.finish_and_clear();
                            return Err(anyhow!("request interrupted"));
                        }
                    }
                    spinner.finish_and_clear();
                }
            }
        }
        unreachable!("the configured API attempt count is non-zero")
    }

    /// One streaming round-trip against the router.
    async fn stream_once(&mut self) -> Result<(Message, Usage)> {
        let started = Instant::now();

        // Refresh the elapsed time while the network request is pending.
        let spinner = if self.print_mode {
            indicatif::ProgressBar::hidden()
        } else {
            ui::spinner("Thinking...")
        };
        let ticker_stop = Arc::new(AtomicBool::new(false));
        let ticker = if self.print_mode {
            None
        } else {
            let pb = spinner.clone();
            let stop = Arc::clone(&ticker_stop);
            Some(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    pb.set_message(ui::spinner_message("Thinking...", started.elapsed()));
                    std::io::stdout().flush().unwrap();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }))
        };

        let response = tokio::select! {
            response = self.api.stream_chat(
                self.conv.windowed_snapshot(context::DEFAULT_HISTORY_TURNS),
                self.tools.clone(),
                Arc::clone(&self.cancel),
            ) => response,
            _ = wait_for_cancel(Arc::clone(&self.cancel)) => {
                Err(anyhow!("request interrupted"))
            }
        };
        let mut rx = match response {
            Ok(rx) => rx,
            Err(e) => {
                ticker_stop.store(true, Ordering::Relaxed);
                if let Some(ticker) = ticker {
                    ticker.abort();
                }
                spinner.finish_and_clear();
                return Err(e);
            }
        };

        let mut renderer = ui::StreamRenderer::new();
        let mut content = String::new();
        let mut pending: Vec<PendingCall> = Vec::new();
        let mut usage = Usage::default();
        let mut failure: Option<String> = None;

        loop {
            let event = tokio::select! {
                event = rx.recv() => event,
                _ = wait_for_cancel(Arc::clone(&self.cancel)) => break,
            };
            let Some(event) = event else { break };
            match event {
                StreamEvent::Content(delta) => {
                    if !self.print_mode && self.cfg.settings.stream_speed == "smooth" {
                        tokio::time::sleep(Duration::from_millis(8)).await;
                    }
                    if !self.print_mode && !renderer.started() {
                        ticker_stop.store(true, Ordering::Relaxed);
                        if let Some(ticker) = &ticker {
                            ticker.abort();
                        }
                        spinner.finish_and_clear();
                    }
                    if !self.print_mode {
                        renderer.push(&delta);
                    }
                    content.push_str(&delta);
                }
                StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    if !self.print_mode {
                        renderer.suppress_code_blocks(true);
                    }
                    if !self.print_mode && !renderer.started() {
                        ticker_stop.store(true, Ordering::Relaxed);
                        if let Some(ticker) = &ticker {
                            ticker.abort();
                        }
                        spinner.finish_and_clear();
                    }
                    if pending.len() <= index {
                        pending.resize_with(index + 1, PendingCall::default);
                    }
                    let slot = &mut pending[index];
                    if let Some(id) = id {
                        if !id.is_empty() {
                            slot.id = id;
                        }
                    }
                    if let Some(name) = name {
                        if !name.is_empty() {
                            slot.name = name;
                        }
                    }
                    slot.arguments.push_str(&arguments);
                }
                StreamEvent::Usage(u) => usage.merge(u),
                StreamEvent::Done => break,
                StreamEvent::Error(e) => {
                    failure = Some(e);
                    break;
                }
            }

            if self.is_cancelled() {
                if !self.print_mode {
                    ui::warn("Generation cancelled.");
                }
                break;
            }
        }

        // Tear the background ticker down before the bar is cleared so it
        // cannot repaint a finished spinner.
        ticker_stop.store(true, Ordering::Relaxed);
        if let Some(ticker) = ticker {
            ticker.abort();
        }
        spinner.finish_and_clear();
        if !self.print_mode {
            renderer.finish();
        }

        if let Some(e) = failure {
            return Err(anyhow!("{e}"));
        }

        // Fill in token accounting when the router omits usage.
        if usage.prompt_tokens == 0 {
            usage.prompt_tokens = self
                .conv
                .messages()
                .iter()
                .map(|m| estimate_tokens(m.content.as_deref().unwrap_or("")))
                .sum();
        }
        if usage.completion_tokens == 0 {
            usage.completion_tokens = estimate_tokens(&content)
                + pending
                    .iter()
                    .map(|p| estimate_tokens(&p.arguments))
                    .sum::<u32>();
        }
        usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
        self.stats.record(usage);

        let calls: Vec<ToolCall> = pending
            .into_iter()
            .enumerate()
            .filter(|(_, p)| !p.name.is_empty())
            .map(|(i, p)| ToolCall {
                id: if p.id.is_empty() {
                    format!("call_{i}")
                } else {
                    p.id
                },
                tool_type: "function".to_string(),
                function: FunctionCall {
                    name: p.name,
                    arguments: p.arguments,
                },
            })
            .collect();

        Ok((Message::assistant_with_tools(Some(content), calls), usage))
    }

    /// Route one tool call to MCP or to the native suite.
    async fn execute_tool(&mut self, name: &str, args: Value) -> ToolOutcome {
        if is_memory_tool(name) {
            let outcome = tools::dispatch(name, args, &mut self.ctx).await;
            if outcome.ok && !self.ctx.dry_run {
                if let Err(error) = self.reload_memory_context() {
                    return ToolOutcome::failure(
                        "memory prompt refresh failed",
                        format!("Memory was changed but prompt refresh failed: {error:#}"),
                    );
                }
            }
            return outcome;
        }
        if self.mcp.is_mcp_tool(name) {
            if self.ctx.dry_run {
                if self.print_mode {
                    eprintln!("dry run · MCP `{name}` not called with arguments {args}");
                }
                return ToolOutcome::success(
                    format!("dry run · {name}"),
                    format!("Dry run: MCP tool `{name}` was not invoked. Arguments: {args}"),
                );
            }
            if self.ctx.gates_shell() {
                let approved = match tools::confirm(
                    &format!("Call MCP tool `{name}` with {args}?"),
                    &mut self.ctx,
                ) {
                    Ok(approved) => approved,
                    Err(error) => {
                        return ToolOutcome::failure("permission prompt failed", error.to_string())
                    }
                };
                if !approved {
                    return ToolOutcome::failure("denied", "User declined the MCP tool call.");
                }
            }
            if !self.print_mode {
                ui::emit_tool_header(name, &args);
            }
            let spinner = if self.print_mode {
                indicatif::ProgressBar::hidden()
            } else {
                ui::spinner(&ui::tool_status(name, &args))
            };
            let outcome = match self.mcp.call(name, args).await {
                Ok(text) => ToolOutcome::success(
                    format!("mcp · {name}"),
                    clamp_output(&text, MAX_TOOL_OUTPUT),
                ),
                Err(e) => ToolOutcome::failure(format!("mcp · {name}"), format!("Error: {e:#}")),
            };
            spinner.finish_and_clear();
            outcome
        } else {
            let spinner = if self.print_mode {
                indicatif::ProgressBar::hidden()
            } else {
                ui::spinner(&ui::tool_status(name, &args))
            };
            let outcome = tools::dispatch(name, args, &mut self.ctx).await;
            spinner.finish_and_clear();
            if matches!(name, "save_user_memory" | "forget_user_memory") && outcome.ok {
                if let Err(error) = self.reload_memory_context() {
                    return ToolOutcome::failure(
                        "memory prompt refresh failed",
                        format!("Memory was changed but prompt refresh failed: {error:#}"),
                    );
                }
            }
            outcome
        }
    }

    /// Remember which files the model mutated so `/artifact` can report them.
    fn record_artifact(&mut self, tool: &str, args: &Value) {
        if !matches!(tool, "write_file" | "edit_file" | "delete_file") {
            return;
        }
        let Some(raw) = args.get("path").and_then(Value::as_str) else {
            return;
        };
        if let Ok(abs) = tools::resolve_path(&self.ctx, raw) {
            if !self.touched.contains(&abs) {
                self.touched.push(abs);
            }
        }
    }

    // -- compaction ---------------------------------------------------------

    /// Condense the transcript into a dense engineering brief (`/compact`).
    pub async fn compact(&mut self) -> Result<String> {
        if self.conv.len() <= 2 {
            return Ok("Nothing to compact yet.".to_string());
        }

        let transcript = truncate(&self.conv.transcript(), 120_000);
        let spinner = ui::spinner("Compacting conversation");
        let brief = self
            .api
            .complete_text(
                COMPACTION_SYSTEM,
                &format!("{COMPACTION_INSTRUCTION}\n\n--- TRANSCRIPT ---\n{transcript}"),
            )
            .await;
        spinner.finish_and_clear();

        let brief = brief?;
        if brief.trim().is_empty() {
            return Ok("Compaction produced an empty summary; history left untouched.".to_string());
        }

        let before = self.conv.compact(&brief);
        self.persist_session()?;
        Ok(format!(
            "Compacted {before} messages into a {}-character brief.",
            brief.chars().count()
        ))
    }

    // -- exits --------------------------------------------------------------

    /// Render the exit analytics block.
    pub fn print_session_summary(&self) {
        ui::print_session_summary(
            self.stats.turns,
            self.stats.prompt_tokens,
            self.stats.completion_tokens,
            self.cost(),
            self.started.elapsed(),
            &self.cfg.model,
        );
    }

    /// Wire in an MCP server and refresh the catalogue (`/mcp add`).
    pub async fn add_mcp_server(&mut self, cfg: McpServerConfig) -> Result<usize> {
        let count = self.mcp.add(cfg).await?;
        self.refresh_tools();
        Ok(count)
    }

    /// Drop an MCP server and refresh the catalogue (`/mcp remove`).
    pub async fn remove_mcp_server(&mut self, name: &str) -> Result<()> {
        self.mcp.remove(name).await?;
        self.refresh_tools();
        Ok(())
    }

    /// Project root, for convenience.
    pub fn root(&self) -> &Path {
        &self.cfg.project_root
    }
}

/// Keep a session file name free of path separators.
///
/// Runs of unsafe characters collapse to a single `-` so that inputs such as
/// `"my session/../x"` produce a tidy `"my-session-x"`.
fn sanitize(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    let mut last_was_dash = false;
    for c in name.trim().chars() {
        if c.is_alphanumeric() || c == '_' {
            cleaned.push(c);
            last_was_dash = false;
        } else if !last_was_dash {
            cleaned.push('-');
            last_was_dash = true;
        }
    }
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "session".to_string()
    } else {
        cleaned
    }
}

fn load_custom_commands(project_root: &Path) -> Result<BTreeMap<String, String>> {
    let mut commands = BTreeMap::new();
    if let Some(global) = crate::config::config_dir() {
        load_command_dir(&global.join("commands"), &mut commands)?;
    }
    load_command_dir(&project_root.join(".pulse/commands"), &mut commands)?;
    Ok(commands)
}

fn load_command_dir(dir: &Path, commands: &mut BTreeMap<String, String>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("reading custom commands from {}", dir.display()))?
    {
        paths.push(entry?.path());
    }
    paths.retain(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"));
    paths.sort();
    for path in paths {
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if name.is_empty()
            || !name.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            continue;
        }
        let template = std::fs::read_to_string(&path)
            .with_context(|| format!("reading custom command {}", path.display()))?;
        commands.insert(name, template);
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct McpFileServer {
    command: String,
    #[serde(default)]
    args: Vec<String>,
}

fn read_mcp_configs(path: &Path, configs: &mut BTreeMap<String, McpServerConfig>) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading MCP configuration {}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing MCP configuration {}", path.display()))?;
    let servers = value
        .get("servers")
        .or_else(|| value.get("mcpServers"))
        .unwrap_or(&value)
        .as_object()
        .with_context(|| {
            format!(
                "MCP configuration {} must contain a server map",
                path.display()
            )
        })?;
    for (name, value) in servers {
        let server: McpFileServer = serde_json::from_value(value.clone())
            .with_context(|| format!("invalid MCP server `{name}` in {}", path.display()))?;
        configs.insert(
            name.clone(),
            McpServerConfig {
                name: name.clone(),
                command: server.command,
                args: server.args,
            },
        );
    }
    Ok(())
}

/// Extract clarifying questions from the end of an assistant message.
pub fn extract_clarifying_question(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let paragraphs: Vec<&str> = trimmed
        .split("\n\n")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(last) = paragraphs.last() {
        if last.ends_with('?') || last.lines().any(|l| l.trim().ends_with('?')) {
            let q_lines: Vec<&str> = last
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect();
            if !q_lines.is_empty() && q_lines.len() <= 6 {
                return Some(q_lines.join("\n"));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_clarifying_question_properly() {
        let text = "I checked the repo.\n\nWhich database would you like to configure?";
        assert_eq!(
            extract_clarifying_question(text),
            Some("Which database would you like to configure?".to_string())
        );

        let no_q = "All files updated successfully.";
        assert_eq!(extract_clarifying_question(no_q), None);
    }

    #[test]
    fn session_names_are_sanitised() {
        assert_eq!(sanitize("my session/../x"), "my-session-x");
        assert_eq!(sanitize(""), "session");
        assert_eq!(sanitize("ok_name"), "ok_name");
    }

    #[test]
    fn request_retry_backoff_is_exponential() {
        assert_eq!(retry_backoff(1), Duration::from_millis(400));
        assert_eq!(retry_backoff(2), Duration::from_millis(800));
    }
}
