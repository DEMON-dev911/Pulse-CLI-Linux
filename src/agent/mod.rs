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

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use futures_util::future::join_all;
use serde_json::Value;

use crate::api::{
    estimate_tokens, parse_tool_arguments, truncate, ApiClient, FunctionCall, Message, StreamEvent,
    ToolCall, ToolDefinition, Usage,
};
use crate::config::AppConfig;
use crate::mcp::{McpManager, McpServerConfig};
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
/// Extra attempts after a transport-level failure.
const MAX_API_RETRIES: usize = 3;
/// Default subprocess timeout handed to [`ToolContext`].
const DEFAULT_TOOL_TIMEOUT: u64 = 120;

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
    cancel: Arc<AtomicBool>,
    started: Instant,
}

impl Agent {
    /// Build the runtime: seed and load skills, resolve the persona, and
    /// assemble the initial tool catalogue.
    pub fn new(cfg: AppConfig, api: ApiClient, cancel: Arc<AtomicBool>) -> Result<Self> {
        let mut ctx = ToolContext::new(
            cfg.project_root.clone(),
            if cfg.vibe { Permission::FullVibe } else { Permission::Balanced },
            DEFAULT_TOOL_TIMEOUT,
        );
        ctx.max_read_bytes = cfg.max_read_bytes;

        let mut skills = SkillLoader::new();
        // Seeding is best-effort: a read-only home directory must not stop boot.
        let _ = skills.seed_defaults();
        let _ = skills.load(&cfg.project_root);

        let persona = Persona::General;
        let rendered = skills.render_prompt(&cfg.project_root, &[]);
        let conv = Conversation::new(personas::build_system_prompt(persona, &cfg, &rendered, false));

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
            cancel,
            started: Instant::now(),
        })
    }

    // -- prompt & catalogue maintenance -------------------------------------

    /// Re-render the system prompt from the current persona, skills and mode.
    pub fn refresh_prompt(&mut self) {
        let rendered = self
            .skills
            .render_prompt(&self.cfg.project_root, &self.requested_skills);
        let prompt =
            personas::build_system_prompt(self.persona, &self.cfg, &rendered, self.plan_mode);
        self.conv.set_system_prompt(prompt);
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

    /// Approximate context weight in bytes (≈ tokens × 4).
    pub fn context_weight(&self) -> usize {
        self.conv.weight_bytes()
    }

    /// Whether the in-flight turn has been cancelled with Ctrl+C.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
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
        self.api.model = model;
        self.refresh_prompt();
    }

    /// Point the client at a new gateway (`/config`).
    pub fn set_base_url(&mut self, base_url: impl Into<String>) {
        let base_url = base_url.into();
        self.cfg.base_url = base_url.clone();
        self.api.base_url = base_url.trim_end_matches('/').to_string();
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
        self.refresh_prompt();
        self.plan_mode
    }

    /// Toggle auto-pilot. Returns the new state.
    pub fn toggle_vibe(&mut self) -> bool {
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
        self.cancel.store(false, Ordering::SeqCst);
        self.conv.push(Message::user(input));
        self.stats.turns += 1;

        ui::print_context_gauge(self.context_weight(), self.conv.len());

        let turn_started = Instant::now();
        let mut turn_usage = Usage::default();
        let mut iterations = 0usize;

        loop {
            if self.is_cancelled() {
                ui::warn("Turn cancelled by user.");
                break;
            }

            iterations += 1;
            if iterations > MAX_ITERATIONS {
                ui::warn(&format!(
                    "Halting after {MAX_ITERATIONS} autonomous steps to avoid a runaway loop."
                ));
                break;
            }

            let (assistant, usage) = self.stream_assistant().await?;
            turn_usage.merge(usage);

            let calls = assistant.tool_calls.clone().unwrap_or_default();
            let had_text = assistant
                .content
                .as_deref()
                .map(|c| !c.trim().is_empty())
                .unwrap_or(false);
            self.conv.push(assistant);

            if calls.is_empty() {
                if !had_text {
                    ui::warn(
                        "The model returned an empty response. Try rephrasing, or check the router.",
                    );
                }
                break;
            }

            // Independent read-only tools are fanned out across the blocking
            // pool, so a multi-file inspection costs one round-trip instead of
            // N. Mutations, shell commands and MCP calls keep their issued
            // order, because side effects must stay deterministic.
            if calls.len() > 1 && calls.iter().all(|c| self.read_only_call(c)) {
                self.run_reads_concurrently(calls).await;
            } else {
                for call in calls {
                    if self.is_cancelled() {
                        break;
                    }
                    let args = parse_tool_arguments(&call.function.arguments);
                    self.record_artifact(&call.function.name, &args);
                    let outcome = self.execute_tool(&call.function.name, args).await;
                    ui::emit_tool_footer(outcome.ok, &outcome.summary);
                    self.conv
                        .push(Message::tool_result(call.id.clone(), outcome.content));
                }
            }
        }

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
        );
        println!();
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
    async fn run_reads_concurrently(&mut self, calls: Vec<ToolCall>) {
        let mut jobs = Vec::with_capacity(calls.len());
        for call in &calls {
            let args = parse_tool_arguments(&call.function.arguments);
            let name = call.function.name.clone();
            let mut ctx = self.ctx.read_view();
            jobs.push(tokio::task::spawn_blocking(move || {
                tools::dispatch_read(&name, args, &mut ctx)
                    .unwrap_or_else(|| ToolOutcome::failure("failed", "tool is not read-only"))
            }));
        }

        let outcomes = join_all(jobs).await;
        for (call, outcome) in calls.iter().zip(outcomes) {
            let outcome = outcome.unwrap_or_else(|e| {
                ToolOutcome::failure("failed", format!("tool task panicked: {e}"))
            });
            ui::emit_tool_footer(outcome.ok, &outcome.summary);
            self.conv
                .push(Message::tool_result(call.id.clone(), outcome.content));
        }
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
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.stream_once().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if attempt > MAX_API_RETRIES {
                        return Err(e);
                    }
                    ui::warn(&format!(
                        "request failed ({e}) — retry {attempt}/{MAX_API_RETRIES}"
                    ));
                    tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                }
            }
        }
    }

    /// One streaming round-trip against the router.
    async fn stream_once(&mut self) -> Result<(Message, Usage)> {
        let started = Instant::now();

        // A dedicated background ticker refreshes the spinner's message
        // (`Brewing... · Thought for 4s`) once a second. Without it the label
        // freezes during the network await, because no stream events arrive to
        // drive the render loop.
        let spinner = ui::spinner("Thinking");
        let ticker_stop = Arc::new(AtomicBool::new(false));
        let ticker = {
            let pb = spinner.clone();
            let stop = Arc::clone(&ticker_stop);
            tokio::spawn(async move {
                let mut step = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let verb = ui::THINKING_VERBS[step % ui::THINKING_VERBS.len()];
                    pb.set_message(ui::spinner_message(verb, started.elapsed()));
                    std::io::stdout().flush().unwrap();
                    step += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            })
        };

        let mut rx = match self
            .api
            .stream_chat(
                self.conv.windowed_snapshot(context::DEFAULT_HISTORY_TURNS),
                self.tools.clone(),
            )
            .await
        {
            Ok(rx) => rx,
            Err(e) => {
                ticker_stop.store(true, Ordering::Relaxed);
                ticker.abort();
                spinner.finish_and_clear();
                return Err(e);
            }
        };

        let mut renderer = ui::StreamRenderer::new();
        let mut content = String::new();
        let mut pending: Vec<PendingCall> = Vec::new();
        let mut usage = Usage::default();
        let mut failure: Option<String> = None;

        while let Some(event) = rx.recv().await {
            match event {
                StreamEvent::Content(delta) => {
                    if !renderer.started() {
                        ticker_stop.store(true, Ordering::Relaxed);
                        ticker.abort();
                        spinner.finish_and_clear();
                    }
                    renderer.push(&delta);
                    content.push_str(&delta);
                }
                StreamEvent::ToolCallDelta { index, id, name, arguments } => {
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
                ui::warn("Generation cancelled.");
                break;
            }
        }

        // Tear the background ticker down before the bar is cleared so it
        // cannot repaint a finished spinner.
        ticker_stop.store(true, Ordering::Relaxed);
        ticker.abort();
        spinner.finish_and_clear();
        renderer.finish();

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
                id: if p.id.is_empty() { format!("call_{i}") } else { p.id },
                tool_type: "function".to_string(),
                function: FunctionCall { name: p.name, arguments: p.arguments },
            })
            .collect();

        Ok((Message::assistant_with_tools(Some(content), calls), usage))
    }

    /// Route one tool call to MCP or to the native suite.
    async fn execute_tool(&mut self, name: &str, args: Value) -> ToolOutcome {
        if self.mcp.is_mcp_tool(name) {
            ui::emit_tool_header(name, &args);
            match self.mcp.call(name, args).await {
                Ok(text) => ToolOutcome::success(
                    format!("mcp · {name}"),
                    clamp_output(&text, MAX_TOOL_OUTPUT),
                ),
                Err(e) => {
                    ToolOutcome::failure(format!("mcp · {name}"), format!("Error: {e:#}"))
                }
            }
        } else {
            tools::dispatch(name, args, &mut self.ctx).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_are_sanitised() {
        assert_eq!(sanitize("my session/../x"), "my-session-x");
        assert_eq!(sanitize(""), "session");
        assert_eq!(sanitize("ok_name"), "ok_name");
    }
}
