//! # Pulse — FreeLLMAPI / OpenAI-compatible HTTP client
//!
//! [`ApiClient`] speaks the streaming and non-streaming variants of
//! `POST /chat/completions`, tolerates keep-alive noise, and surfaces transport
//! failures as ordinary errors so the agent can retry them.

use std::collections::BTreeMap;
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
        })
    }

    pub(crate) fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    pub(crate) fn models_url(&self) -> String {
        format!("{}/models", self.base_url)
    }

    /// Fast reachability probe used by the startup banner.
    ///
    /// Returns `online (<code>)` for a 2xx response and `reachable (<code>)`
    /// for any other response the server bothered to answer.
    pub async fn probe(&self) -> Result<String> {
        let fut = self
            .client
            .get(self.models_url())
            .bearer_auth(&self.api_key)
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
    ) -> Result<mpsc::UnboundedReceiver<StreamEvent>> {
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

        let resp = self
            .client
            .post(self.chat_url())
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.chat_url()))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("LLM API error {} — {}", status.as_u16(), truncate(&body, 600));
        }

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut done_sent = false;

            while let Some(chunk) = stream.next().await {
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
                                Ok(v) => handle_chunk(&v, &tx),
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

        let resp = self
            .client
            .post(self.chat_url())
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.chat_url()))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("LLM API error {} — {}", status.as_u16(), truncate(&body, 600));
        }

        let v: Value = serde_json::from_str(&body)
            .with_context(|| format!("malformed response: {}", truncate(&body, 400)))?;

        let choice = v
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
            .ok_or_else(|| anyhow!("router returned no choices"))?;

        let message: Message = serde_json::from_value(
            choice.get("message").cloned().unwrap_or(Value::Null),
        )
        .unwrap_or_default();

        Ok((message, parse_usage(v.get("usage").unwrap_or(&Value::Null))))
    }

    /// Convenience helper: single-shot prose completion.
    pub async fn complete_text(&self, system: &str, user: &str) -> Result<String> {
        let msgs = vec![Message::system(system), Message::user(user)];
        let (msg, _) = self.complete_chat(&msgs, None).await?;
        Ok(msg.content.unwrap_or_default())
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
                let _ = tx.send(StreamEvent::ToolCallDelta { index, id, name, arguments });
            }
        }
    }
}

/// Deserialise `GET /models` output into `id → owned_by` for `/model` listing.
pub async fn list_models(client: &ApiClient) -> Result<BTreeMap<String, String>> {
    let resp = client
        .client
        .get(client.models_url())
        .bearer_auth(&client.api_key)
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
