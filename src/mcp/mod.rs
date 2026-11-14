//! # Pulse — Model Context Protocol (STDIO) client
//!
//! An asynchronous client for [MCP](https://modelcontextprotocol.io) servers
//! that speak newline-delimited JSON-RPC 2.0 over a child process' standard
//! streams.
//!
//! Each configured server is spawned as a background child process. After the
//! `initialize` / `notifications/initialized` handshake the client polls
//! `tools/list`, exposes every discovered external tool under a namespaced
//! (`<server>__<tool>`) name, and forwards `tools/call` invocations back to the
//! owning server. Tools are surfaced to the model by merging
//! [`McpManager::to_tool_definitions`] into Pulse's native tool catalogue.
//!
//! Concurrency model: a per-server reader task parses stdout and forwards
//! frames over an `mpsc` channel to a router task, which resolves the
//! `oneshot` sender registered for each in-flight request id. This keeps
//! stdout owned by a single task and avoids a global lock around the child's
//! descriptors.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::timeout;

use crate::api::ToolDefinition;

/// MCP protocol revision advertised during the handshake.
const PROTOCOL_VERSION: &str = "2024-11-05";

/// How long a single JSON-RPC request may wait for its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// JSON-RPC error code meaning the requested method is not implemented.
const METHOD_NOT_FOUND: i64 = -32601;

/// Number of trailing stderr lines retained for failure diagnostics.
const STDERR_TAIL_LINES: usize = 20;

/// In-flight requests, keyed by JSON-RPC id, awaiting their response frame.
type PendingMap = Mutex<HashMap<u64, oneshot::Sender<Value>>>;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Declarative description of an MCP server to launch.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// Logical name used for namespacing tools and for `remove` / `test`.
    pub name: String,
    /// Executable to run (resolved via `PATH`).
    pub command: String,
    /// Command-line arguments passed to the executable.
    pub args: Vec<String>,
}

/// A single tool advertised by an MCP server.
#[derive(Debug, Clone)]
pub struct McpTool {
    /// Fully-qualified name exposed to the model, e.g. "github__create_issue".
    pub qualified_name: String,
    /// Name of the owning server.
    pub server: String,
    /// Tool name as reported by the server (used for `tools/call`).
    pub original_name: String,
    /// Human-readable description forwarded to the model.
    pub description: String,
    /// JSON schema describing the tool's arguments.
    pub input_schema: serde_json::Value,
}

/// Snapshot of a managed server, as returned by [`McpManager::list`].
#[derive(Debug, Clone)]
pub struct McpServerInfo {
    /// Logical server name.
    pub name: String,
    /// Rendered command line that was launched.
    pub command: String,
    /// Lifecycle status: `"connected"` or `"failed: <reason>"`.
    pub status: String,
    /// Number of tools currently discovered on the server.
    pub tool_count: usize,
}

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

/// Live handle to one spawned MCP server.
struct ServerHandle {
    /// Logical server name.
    name: String,
    /// Rendered command line, kept for display.
    command_line: String,
    /// The child process; dropped (and killed via `kill_on_drop`) on removal.
    child: Child,
    /// The child's stdin, used to write JSON-RPC frames.
    stdin: ChildStdin,
    /// In-flight requests awaiting a response.
    pending: std::sync::Arc<PendingMap>,
    /// Ring buffer of recent stderr lines, for failure diagnostics.
    stderr_tail: std::sync::Arc<Mutex<Vec<String>>>,
    /// Tools discovered via `tools/list`.
    tools: Vec<McpTool>,
    /// Lifecycle status reported by [`McpManager::list`].
    status: String,
    /// Next JSON-RPC id to allocate (strictly increasing).
    next_id: u64,
}

/// A JSON-RPC error response, preserved as a concrete type so callers can
/// inspect the numeric `code` (e.g. to treat `-32601` as "unsupported").
#[derive(Debug)]
struct RpcError {
    /// JSON-RPC error code.
    code: i64,
    /// Human-readable error message.
    message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// Owns every configured MCP server, their discovered tools and their
/// background I/O tasks.
pub struct McpManager {
    /// Servers in insertion order.
    servers: Vec<ServerHandle>,
}

impl McpManager {
    /// Create an empty manager with no servers attached.
    pub fn new() -> Self {
        Self {
            servers: Vec::new(),
        }
    }

    /// Spawn and hand-shake a server, then discover its tools.
    ///
    /// Returns the number of tools discovered. A server that launches but
    /// fails its handshake or `tools/list` is retained with a
    /// `"failed: <reason>"` status and contributes `0` tools. Only a server
    /// that cannot be spawned at all yields an `Err`.
    ///
    /// Adding a server whose name already exists replaces (and kills) the
    /// previous instance.
    pub async fn add(&mut self, cfg: McpServerConfig) -> anyhow::Result<usize> {
        // Replace any existing server registered under the same name.
        self.forget(&cfg.name);

        let handle = spawn_server(&cfg).await?;
        self.servers.push(handle);
        let idx = self.servers.len() - 1;

        if let Err(err) = self.handshake(idx).await {
            let reason = failure_reason(&self.servers[idx], &err).await;
            self.servers[idx].status = format!("failed: {reason}");
            return Ok(0);
        }

        match self.list_tools(idx).await {
            Ok(tools) => {
                let count = tools.len();
                self.servers[idx].tools = tools;
                self.servers[idx].status = "connected".to_string();
                Ok(count)
            }
            Err(err) => {
                let reason = failure_reason(&self.servers[idx], &err).await;
                self.servers[idx].status = format!("failed: {reason}");
                Ok(0)
            }
        }
    }

    /// Terminate a server and forget its tools.
    ///
    /// Dropping the child process kills it (`kill_on_drop`). Removing an
    /// unknown name is a no-op.
    pub async fn remove(&mut self, name: &str) -> anyhow::Result<()> {
        if let Some(idx) = self.index_of(name) {
            let mut handle = self.servers.remove(idx);
            let _ = handle.child.start_kill();
            // `handle` is dropped here; `kill_on_drop` guarantees termination.
        }
        Ok(())
    }

    /// Snapshot every managed server for display.
    pub fn list(&self) -> Vec<McpServerInfo> {
        self.servers
            .iter()
            .map(|server| McpServerInfo {
                name: server.name.clone(),
                command: server.command_line.clone(),
                status: server.status.clone(),
                tool_count: server.tools.len(),
            })
            .collect()
    }

    /// Probe a server's live capabilities.
    ///
    /// Returns its current tool list plus any resource-template URI templates.
    /// A JSON-RPC "method not found" (`-32601`) from
    /// `resources/templates/list` is reported as "no resource templates"
    /// rather than an error.
    pub async fn test(&mut self, name: &str) -> anyhow::Result<(Vec<McpTool>, Vec<String>)> {
        let idx = self
            .index_of(name)
            .ok_or_else(|| anyhow!("no MCP server named `{name}`"))?;

        let tools = self.list_tools(idx).await?;

        let resource_templates = match request(
            &mut self.servers[idx],
            "resources/templates/list",
            json!({}),
        )
        .await
        {
            Ok(result) => parse_resource_templates(&result),
            Err(err) => match err.downcast_ref::<RpcError>() {
                Some(rpc) if rpc.code == METHOD_NOT_FOUND => Vec::new(),
                _ => return Err(err.context("resources/templates/list request failed")),
            },
        };

        Ok((tools, resource_templates))
    }

    /// Every tool discovered across all connected servers.
    pub fn tools(&self) -> Vec<McpTool> {
        self.servers
            .iter()
            .flat_map(|server| server.tools.iter().cloned())
            .collect()
    }

    /// Whether `qualified_name` refers to a tool owned by an MCP server.
    pub fn is_mcp_tool(&self, qualified_name: &str) -> bool {
        self.servers.iter().any(|server| {
            server
                .tools
                .iter()
                .any(|t| t.qualified_name == qualified_name)
        })
    }

    /// Invoke an MCP tool and return its text output.
    ///
    /// The response's `content` parts are concatenated; `isError: true` is
    /// surfaced as an `Err` carrying the same text.
    pub async fn call(
        &mut self,
        qualified_name: &str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<String> {
        let (idx, original_name) = self
            .servers
            .iter()
            .enumerate()
            .find_map(|(idx, server)| {
                server
                    .tools
                    .iter()
                    .find(|t| t.qualified_name == qualified_name)
                    .map(|t| (idx, t.original_name.clone()))
            })
            .ok_or_else(|| anyhow!("unknown MCP tool `{qualified_name}`"))?;

        let server_name = self.servers[idx].name.clone();
        let params = json!({ "name": original_name, "arguments": arguments });

        let result = request(&mut self.servers[idx], "tools/call", params)
            .await
            .with_context(|| {
                format!("MCP server `{server_name}` failed to run `{original_name}`")
            })?;

        render_call_result(&server_name, &original_name, &result)
    }

    /// Merge MCP tools into Pulse's native tool-definition array.
    pub fn to_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.tools()
            .iter()
            .map(|tool| {
                // Attribute each tool to its owning server so the model knows
                // which MCP process will service the call.
                let description = if tool.description.trim().is_empty() {
                    format!("MCP tool served by `{}`", tool.server)
                } else {
                    format!("{} (MCP server `{}`)", tool.description, tool.server)
                };
                ToolDefinition::new(
                    &tool.qualified_name,
                    &description,
                    tool.input_schema.clone(),
                )
            })
            .collect()
    }

    /// Position of a server in insertion order.
    fn index_of(&self, name: &str) -> Option<usize> {
        self.servers.iter().position(|server| server.name == name)
    }

    /// Kill and remove a server without reporting whether it existed.
    fn forget(&mut self, name: &str) {
        if let Some(idx) = self.index_of(name) {
            let mut handle = self.servers.remove(idx);
            let _ = handle.child.start_kill();
        }
    }

    /// Perform the `initialize` / `notifications/initialized` handshake.
    async fn handshake(&mut self, idx: usize) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "pulse", "version": env!("CARGO_PKG_VERSION") },
        });
        request(&mut self.servers[idx], "initialize", params)
            .await
            .context("initialize handshake failed")?;
        notify(&mut self.servers[idx], "notifications/initialized", None)
            .await
            .context("notifications/initialized failed")?;
        Ok(())
    }

    /// Poll `tools/list` and parse the discovered tools.
    async fn list_tools(&mut self, idx: usize) -> Result<Vec<McpTool>> {
        let server_name = self.servers[idx].name.clone();
        let result = request(&mut self.servers[idx], "tools/list", json!({}))
            .await
            .context("tools/list request failed")?;
        Ok(parse_tools(&server_name, &result))
    }
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Process lifecycle
// ---------------------------------------------------------------------------

/// Spawn a child process and wire up its I/O tasks.
async fn spawn_server(cfg: &McpServerConfig) -> Result<ServerHandle> {
    let mut command = Command::new(&cfg.command);
    command
        .args(&cfg.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().with_context(|| {
        format!(
            "failed to spawn MCP server `{}` ({})",
            cfg.name, cfg.command
        )
    })?;

    let stdin = child
        .stdin
        .take()
        .context("MCP server stdin was not captured")?;
    let stdout = child
        .stdout
        .take()
        .context("MCP server stdout was not captured")?;
    let stderr = child.stderr.take();

    let pending = std::sync::Arc::new(PendingMap::new(HashMap::new()));
    let stderr_tail = std::sync::Arc::new(Mutex::new(Vec::new()));
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<Value>();

    // Reader task: parse each stdout line and forward the frame downstream.
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(trimmed) {
                // Non-JSON diagnostics on stdout are tolerated and skipped.
                Ok(value) => {
                    if frame_tx.send(value).is_err() {
                        break;
                    }
                }
                Err(_) => continue,
            }
        }
        // Dropping `frame_tx` closes the channel, unblocking the router task.
    });

    // Router task: resolve each response frame to its waiting `oneshot` sender.
    {
        let pending = std::sync::Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(value) = frame_rx.recv().await {
                // Only responses carry an `id`; `notifications/*` are ignored.
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let sender = pending.lock().await.remove(&id);
                    if let Some(sender) = sender {
                        let _ = sender.send(value);
                    }
                }
            }
            // Reader stopped: fail every outstanding request with a transport error.
            pending.lock().await.clear();
        });
    }

    // Stderr drain: keeps the child from blocking on a full pipe and retains a
    // short tail of diagnostics.
    if let Some(stderr) = stderr {
        let stderr_tail = std::sync::Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = stderr_tail.lock().await;
                if tail.len() >= STDERR_TAIL_LINES {
                    tail.remove(0);
                }
                tail.push(line);
            }
        });
    }

    Ok(ServerHandle {
        name: cfg.name.clone(),
        command_line: render_command(cfg),
        child,
        stdin,
        pending,
        stderr_tail,
        tools: Vec::new(),
        status: "connecting".to_string(),
        next_id: 1,
    })
}

// ---------------------------------------------------------------------------
// JSON-RPC transport
// ---------------------------------------------------------------------------

/// Send a request and await its response, timing out after [`REQUEST_TIMEOUT`].
async fn request(handle: &mut ServerHandle, method: &str, params: Value) -> Result<Value> {
    let id = handle.next_id;
    handle.next_id += 1;

    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });

    let (tx, rx) = oneshot::channel();
    handle.pending.lock().await.insert(id, tx);

    if let Err(err) = write_message(&mut handle.stdin, &frame).await {
        handle.pending.lock().await.remove(&id);
        return Err(err).with_context(|| format!("failed to send `{method}` to `{}`", handle.name));
    }

    let response = match timeout(REQUEST_TIMEOUT, rx).await {
        Ok(Ok(value)) => value,
        Ok(Err(_)) => bail!(
            "MCP server `{}` closed the connection while awaiting `{method}`",
            handle.name
        ),
        Err(_) => {
            handle.pending.lock().await.remove(&id);
            bail!(
                "MCP server `{}` timed out after {}s while awaiting `{method}`",
                handle.name,
                REQUEST_TIMEOUT.as_secs()
            );
        }
    };

    if let Some(error) = response.get("error").filter(|value| !value.is_null()) {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        return Err(anyhow::Error::new(RpcError { code, message }));
    }

    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

/// Send a notification (a JSON-RPC frame with no `id`) and flush it.
async fn notify(handle: &mut ServerHandle, method: &str, params: Option<Value>) -> Result<()> {
    let mut frame = json!({ "jsonrpc": "2.0", "method": method });
    if let Some(params) = params {
        frame["params"] = params;
    }
    write_message(&mut handle.stdin, &frame)
        .await
        .with_context(|| format!("failed to send `{method}` to `{}`", handle.name))
}

/// Serialise a frame as newline-delimited JSON and flush it to the child.
async fn write_message(stdin: &mut ChildStdin, frame: &Value) -> Result<()> {
    let mut line = serde_json::to_string(frame).context("failed to serialise MCP frame")?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .context("failed to write to MCP server stdin")?;
    stdin
        .flush()
        .await
        .context("failed to flush MCP server stdin")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

/// Parse a `tools/list` result into namespaced [`McpTool`]s.
fn parse_tools(server: &str, result: &Value) -> Vec<McpTool> {
    let namespace = sanitize(server);
    let mut tools = Vec::new();

    if let Some(entries) = result.get("tools").and_then(Value::as_array) {
        for entry in entries {
            let original_name = match entry.get("name").and_then(Value::as_str) {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => continue,
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_schema = entry
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));

            tools.push(McpTool {
                qualified_name: format!("{namespace}__{original_name}"),
                server: server.to_string(),
                original_name,
                description,
                input_schema,
            });
        }
    }

    tools
}

/// Extract URI templates from a `resources/templates/list` result.
fn parse_resource_templates(result: &Value) -> Vec<String> {
    result
        .get("resourceTemplates")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    entry
                        .get("uriTemplate")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Flatten a `tools/call` result into a single string for the model.
fn render_call_result(server: &str, tool: &str, result: &Value) -> Result<String> {
    // Defensive: some servers reply with a bare string.
    if let Some(text) = result.as_str() {
        return Ok(text.to_string());
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                // Non-text parts (images, resources) are summarised by type.
                Some(other) => parts.push(format!("[{other} content omitted]")),
                None => {
                    if let Some(text) = part.as_str() {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }

    let joined = parts.join("\n");

    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        bail!("MCP tool `{tool}` on server `{server}` returned an error: {joined}");
    }

    if joined.is_empty() {
        // Fall back to the raw result so the model still receives a payload.
        return Ok(result.to_string());
    }

    Ok(joined)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Render a config as a single displayable command line.
fn render_command(cfg: &McpServerConfig) -> String {
    if cfg.args.is_empty() {
        cfg.command.clone()
    } else {
        format!("{} {}", cfg.command, cfg.args.join(" "))
    }
}

/// Replace every non-`[A-Za-z0-9_]` character with `_`.
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Build a failure reason, appending any recent stderr lines.
async fn failure_reason(handle: &ServerHandle, err: &anyhow::Error) -> String {
    let detail = format!("{err:#}");
    let tail = handle.stderr_tail.lock().await;
    let captured: Vec<&String> = tail.iter().filter(|line| !line.trim().is_empty()).collect();
    if captured.is_empty() {
        return detail;
    }
    let joined = captured
        .iter()
        .map(|line| line.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    format!("{detail}; stderr: {joined}")
}
