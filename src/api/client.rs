//! # Pulse — OpenAI-compatible HTTP client
//!
//! [`ApiClient`] speaks the streaming and non-streaming variants of
//! `POST /chat/completions`, tolerates keep-alive noise, and surfaces transport
//! failures as ordinary errors so the agent can retry them.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{parse_usage, truncate, Message, StreamEvent, ToolDefinition, Usage};
use crate::config::AppConfig;

/// A streaming + buffered client for an OpenAI-compatible router.
#[derive(Clone)]
pub struct ApiClient {
    pub(crate) client: Client,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    anthropic: bool,
    rate_limits: Arc<Mutex<RateLimitSnapshot>>,
}

#[derive(Debug, Clone, Default)]
pub struct RateLimitSnapshot {
    pub remaining_requests: Option<String>,
    pub remaining_tokens: Option<String>,
    pub reset: Option<String>,
}

impl RateLimitSnapshot {
    fn update(&mut self, headers: &reqwest::header::HeaderMap) {
        let value = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        if let Some(value) = value("x-ratelimit-remaining-requests") {
            self.remaining_requests = Some(value);
        }
        if let Some(value) = value("x-ratelimit-remaining-tokens") {
            self.remaining_tokens = Some(value);
        }
        if let Some(value) = value("x-ratelimit-reset") {
            self.reset = Some(value);
        }
    }
}

impl ApiClient {
    /// Build a client from the resolved configuration.
    pub fn new(cfg: &AppConfig) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(cfg.request_timeout))
            // Persistent, pre-warmed connection pool: every turn after the first
            // reuses a warm socket, skipping the TCP/TLS handshake entirely.
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .user_agent(concat!("pulse/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to construct the HTTP client")?;

        Ok(Self {
            client,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key: cfg.api_key.clone(),
            model: cfg.model.clone(),
            anthropic: false,
            rate_limits: Arc::new(Mutex::new(RateLimitSnapshot::default())),
        })
    }

    pub fn rate_limits(&self) -> RateLimitSnapshot {
        self.rate_limits
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }

    pub fn clear_rate_limits(&self) {
        if let Ok(mut state) = self.rate_limits.lock() {
            *state = RateLimitSnapshot::default();
        }
    }

    pub fn set_provider(&mut self, provider: &str) {
        self.anthropic = provider.eq_ignore_ascii_case("anthropic");
    }

    fn update_rate_limits(&self, headers: &reqwest::header::HeaderMap) {
        if let Ok(mut state) = self.rate_limits.lock() {
            state.update(headers);
        }
    }

    pub(crate) fn chat_url(&self) -> String {
        if self.anthropic {
            format!("{}/messages", self.base_url)
        } else {
            format!("{}/chat/completions", self.base_url)
        }
    }

    pub(crate) fn models_url(&self) -> String {
        format!("{}/models", self.base_url)
    }

    /// Fast reachability probe used by the startup banner.
    ///
    /// Returns `online (<code>)` for a 2xx response and `reachable (<code>)`
    /// for any other response the server bothered to answer.
    pub async fn probe(&self) -> Result<String> {
        let fut = with_auth(
            self.client.get(self.models_url()),
            self.anthropic,
            &self.api_key,
        )
        .send();
        let resp = tokio::time::timeout(Duration::from_secs(4), fut)
            .await
            .map_err(|_| anyhow!("endpoint timed out"))?
            .context("endpoint unreachable")?;
        if resp.status().is_success() {
            Ok(format!("online ({})", resp.status().as_u16()))
        } else {
            Ok(format!("reachable ({})", resp.status().as_u16()))
        }
    }

    /// Begin a streaming completion.
    ///
    /// Connection-level failures are returned synchronously (so the agent can
    /// retry), while mid-stream failures are surfaced as [`StreamEvent::Error`].
    pub async fn stream_chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        cancel: Arc<AtomicBool>,
    ) -> Result<mpsc::UnboundedReceiver<StreamEvent>> {
        let payload = if self.anthropic {
            anthropic_payload(&self.model, &messages, Some(&tools), true)?
        } else {
            let mut payload = json!({
                "model": self.model,
                "messages": messages,
                "stream": true,
                "stream_options": { "include_usage": true },
            });
            if !tools.is_empty() {
                payload["tools"] = serde_json::to_value(&tools)?;
                payload["tool_choice"] = json!("auto");
            }
            payload
        };
        let mut request = self.client.post(self.chat_url()).json(&payload);
        request = if self.anthropic {
            request
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
        } else {
            request.bearer_auth(&self.api_key)
        };
        let resp = request
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.chat_url()))?;

        self.update_rate_limits(resp.headers());
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "LLM API error {} — {}",
                status.as_u16(),
                truncate(&body, 600)
            );
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let anthropic_stream = self.anthropic;
        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut done_sent = false;

            loop {
                let chunk = tokio::select! {
                    chunk = stream.next() => chunk,
                    _ = wait_for_cancel(Arc::clone(&cancel)) => return,
                };
                let Some(chunk) = chunk else { break };
                match chunk {
                    Ok(bytes) => {
                        buf.push_str(&String::from_utf8_lossy(&bytes));
                        while let Some(idx) = buf.find('\n') {
                            let line = buf[..idx].trim_end_matches('\r').to_string();
                            buf.drain(..=idx);

                            let line = line.trim();
                            if line.is_empty() || line.starts_with(':') {
                                continue;
                            }
                            let data = match line.strip_prefix("data:") {
                                Some(d) => d.trim(),
                                None => continue,
                            };
                            if data == "[DONE]" {
                                if !done_sent {
                                    done_sent = true;
                                    let _ = tx.send(StreamEvent::Done);
                                }
                                continue;
                            }
                            match serde_json::from_str::<Value>(data) {
                                Ok(v) => {
                                    if anthropic_stream {
                                        handle_anthropic_chunk(&v, &tx);
                                    } else {
                                        handle_chunk(&v, &tx);
                                    }
                                }
                                Err(_) => {
                                    // Tolerate keep-alive noise / partial frames.
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(StreamEvent::Error(format!("stream failure: {e}")));
                        return;
                    }
                }
            }
            if !done_sent {
                let _ = tx.send(StreamEvent::Done);
            }
        });

        Ok(rx)
    }

    /// Buffered completion — used for `/compact`, `/commit` and similar
    /// side-channel work where live token rendering is unnecessary.
    pub async fn complete_chat(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
    ) -> Result<(Message, Usage)> {
        let payload = if self.anthropic {
            anthropic_payload(&self.model, messages, tools, false)?
        } else {
            let mut payload = json!({
                "model": self.model,
                "messages": messages,
                "stream": false,
            });
            if let Some(t) = tools {
                if !t.is_empty() {
                    payload["tools"] = serde_json::to_value(t)?;
                    payload["tool_choice"] = json!("auto");
                }
            }
            payload
        };

        let mut request = self.client.post(self.chat_url()).json(&payload);
        request = if self.anthropic {
            request
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
        } else {
            request.bearer_auth(&self.api_key)
        };
        let resp = request
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.chat_url()))?;

        self.update_rate_limits(resp.headers());
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "LLM API error {} — {}",
                status.as_u16(),
                truncate(&body, 600)
            );
        }

        let v: Value = serde_json::from_str(&body)
            .with_context(|| format!("malformed response: {}", truncate(&body, 400)))?;

        if self.anthropic {
            let message = anthropic_message(&v)?;
            let usage = anthropic_usage(v.get("usage").unwrap_or(&Value::Null));
            Ok((message, usage))
        } else {
            let choice = v
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .ok_or_else(|| anyhow!("router returned no choices"))?;

            let message: Message =
                serde_json::from_value(choice.get("message").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default();

            Ok((message, parse_usage(v.get("usage").unwrap_or(&Value::Null))))
        }
    }

    /// Convenience helper: single-shot prose completion.
    pub async fn complete_text(&self, system: &str, user: &str) -> Result<String> {
        let msgs = vec![Message::system(system), Message::user(user)];
        let (msg, _) = self.complete_chat(&msgs, None).await?;
        Ok(msg.content.unwrap_or_default())
    }
}

async fn wait_for_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn with_auth(
    request: reqwest::RequestBuilder,
    anthropic: bool,
    api_key: &str,
) -> reqwest::RequestBuilder {
    if anthropic {
        request
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
    } else if api_key.is_empty() {
        request
    } else {
        request.bearer_auth(api_key)
    }
}

fn anthropic_payload(
    model: &str,
    messages: &[Message],
    tools: Option<&[ToolDefinition]>,
    stream: bool,
) -> Result<Value> {
    let mut system = Vec::new();
    let mut converted = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "system" => {
                if let Some(content) = &message.content {
                    system.push(content.clone());
                }
            }
            "tool" => {
                converted.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id.as_deref().unwrap_or_default(),
                        "content": message.content.as_deref().unwrap_or_default(),
                    }],
                }));
            }
            role => {
                let mut blocks = Vec::new();
                if let Some(content) = &message.content {
                    if !content.is_empty() {
                        blocks.push(json!({"type": "text", "text": content}));
                    }
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let input = serde_json::from_str::<Value>(&call.function.arguments)
                            .with_context(|| {
                                format!(
                                    "invalid arguments for Anthropic tool call `{}`",
                                    call.function.name
                                )
                            })?;
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.function.name,
                            "input": input,
                        }));
                    }
                }
                converted.push(json!({
                    "role": if role == "assistant" { "assistant" } else { "user" },
                    "content": blocks,
                }));
            }
        }
    }

    let mut payload = json!({
        "model": model,
        "max_tokens": 8192,
        "messages": converted,
        "stream": stream,
    });
    if !system.is_empty() {
        payload["system"] = json!(system.join("\n\n"));
    }
    if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
        payload["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.function.name,
                        "description": tool.function.description,
                        "input_schema": tool.function.parameters,
                    })
                })
                .collect(),
        );
    }
    Ok(payload)
}

fn anthropic_usage(v: &Value) -> Usage {
    let prompt_tokens = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    let completion_tokens = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
    }
}

fn anthropic_message(v: &Value) -> Result<Message> {
    let blocks = v
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Anthropic returned no message content"))?;
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(value) = block.get("text").and_then(Value::as_str) {
                    text.push_str(value);
                }
            }
            Some("tool_use") => {
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("Anthropic tool call has no name"))?;
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("Anthropic tool call has no id"))?;
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                calls.push(super::ToolCall {
                    id: id.to_string(),
                    tool_type: "function".to_string(),
                    function: super::FunctionCall {
                        name: name.to_string(),
                        arguments: input.to_string(),
                    },
                });
            }
            _ => {}
        }
    }
    Ok(Message::assistant_with_tools(
        (!text.is_empty()).then_some(text),
        calls,
    ))
}

fn handle_anthropic_chunk(v: &Value, tx: &mpsc::UnboundedSender<StreamEvent>) {
    match v.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            if let Some(usage) = v.get("message").and_then(|message| message.get("usage")) {
                let usage = anthropic_usage(usage);
                if usage.total_tokens > 0 {
                    let _ = tx.send(StreamEvent::Usage(usage));
                }
            }
        }
        Some("message_delta") => {
            if let Some(usage) = v.get("usage") {
                let completion_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                if completion_tokens > 0 {
                    let _ = tx.send(StreamEvent::Usage(Usage {
                        prompt_tokens: 0,
                        completion_tokens,
                        total_tokens: 0,
                    }));
                }
            }
        }
        Some("content_block_start") => {
            if let Some(block) = v
                .get("content_block")
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            {
                let id = block.get("id").and_then(Value::as_str).map(str::to_string);
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let index = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let _ = tx.send(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments: String::new(),
                });
            }
        }
        Some("content_block_delta") => {
            let Some(delta) = v.get("delta") else { return };
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        let _ = tx.send(StreamEvent::Content(text.to_string()));
                    }
                }
                Some("input_json_delta") => {
                    let arguments = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let index = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let _ = tx.send(StreamEvent::ToolCallDelta {
                        index,
                        id: None,
                        name: None,
                        arguments,
                    });
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Translate one SSE JSON frame into [`StreamEvent`]s.
fn handle_chunk(v: &Value, tx: &mpsc::UnboundedSender<StreamEvent>) {
    if let Some(usage) = v.get("usage") {
        if !usage.is_null() {
            let u = parse_usage(usage);
            if u.total_tokens > 0 || u.prompt_tokens > 0 || u.completion_tokens > 0 {
                let _ = tx.send(StreamEvent::Usage(u));
            }
        }
    }

    let choices = match v.get("choices").and_then(Value::as_array) {
        Some(c) => c,
        None => return,
    };

    for choice in choices {
        // Standard streaming envelope; fall back to `message` for routers that
        // emit a single non-delta frame while `stream: true`.
        let delta = choice.get("delta").or_else(|| choice.get("message"));
        let delta = match delta {
            Some(d) if !d.is_null() => d,
            _ => continue,
        };

        if let Some(content) = delta.get("content") {
            if let Some(text) = content.as_str() {
                if !text.is_empty() {
                    let _ = tx.send(StreamEvent::Content(text.to_string()));
                }
            }
        }

        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let func = tc.get("function");
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let arguments = func
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let _ = tx.send(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments,
                });
            }
        }
    }
}

/// Deserialise `GET /models` output into `id → owned_by` for `/model` listing.
pub async fn list_models(client: &ApiClient) -> Result<BTreeMap<String, String>> {
    let resp = with_auth(
        client.client.get(client.models_url()),
        client.anthropic,
        &client.api_key,
    )
    .send()
    .await?;
    let body: Value = resp.json().await?;
    let mut out = BTreeMap::new();
    if let Some(arr) = body.get("data").and_then(Value::as_array) {
        for m in arr {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                let owner = m
                    .get("owned_by")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                out.insert(id.to_string(), owner);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_payload_translates_system_tools_and_tool_results() {
        let messages = vec![
            Message::system("Follow the project rules."),
            Message::assistant_with_tools(
                Some("I will inspect this.".into()),
                vec![super::super::ToolCall {
                    id: "call_1".into(),
                    tool_type: "function".into(),
                    function: super::super::FunctionCall {
                        name: "read_file".into(),
                        arguments: r#"{"path":"README.md"}"#.into(),
                    },
                }],
            ),
            Message::tool_result("call_1", "README contents"),
        ];
        let tools = vec![ToolDefinition::new(
            "read_file",
            "Read a file",
            json!({"type":"object","properties":{"path":{"type":"string"}}}),
        )];
        let payload = anthropic_payload("claude-sonnet-4-5", &messages, Some(&tools), true)
            .expect("payload should be valid");

        assert_eq!(payload["system"], "Follow the project rules.");
        assert_eq!(payload["messages"][0]["content"][1]["type"], "tool_use");
        assert_eq!(
            payload["messages"][1]["content"][0]["tool_use_id"],
            "call_1"
        );
        assert_eq!(payload["tools"][0]["name"], "read_file");
        assert_eq!(payload["stream"], true);
    }

    #[test]
    fn anthropic_response_translates_text_tool_calls_and_usage() {
        let response = json!({
            "content": [
                {"type":"text","text":"Checking the file."},
                {"type":"tool_use","id":"tool_1","name":"read_file","input":{"path":"README.md"}}
            ],
            "usage": {"input_tokens": 25, "output_tokens": 8}
        });
        let message = anthropic_message(&response).expect("message should parse");
        assert_eq!(message.content.as_deref(), Some("Checking the file."));
        let call = &message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.function.name, "read_file");
        assert_eq!(call.function.arguments, r#"{"path":"README.md"}"#);
        assert_eq!(
            anthropic_usage(&response["usage"]),
            Usage {
                prompt_tokens: 25,
                completion_tokens: 8,
                total_tokens: 33,
            }
        );
    }
}
