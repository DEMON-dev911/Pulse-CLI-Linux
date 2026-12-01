//! # Pulse — OpenAI-compatible HTTP client
//!
//! [`ApiClient`] speaks the streaming and non-streaming variants of
//! `POST /chat/completions`, tolerates keep-alive noise, and surfaces transport
//! failures as ordinary errors so the agent can retry them.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{parse_usage, truncate, Message, StreamEvent, ToolDefinition, Usage};
use crate::config::{AppConfig, CandidateProvider};

/// A streaming + buffered client for an OpenAI-compatible router.
#[derive(Clone)]
pub struct ApiClient {
    pub(crate) client: Client,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    anthropic: bool,
    routes: Arc<Mutex<Vec<CandidateProvider>>>,
    active_route: Arc<Mutex<usize>>,
    active_key_indices: Arc<Mutex<Vec<usize>>>,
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
            .connect_timeout(Duration::from_secs(20))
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

        let initial = CandidateProvider {
            label: crate::config::label_for_url(&cfg.base_url),
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key: cfg.api_key.clone(),
            api_keys: (!cfg.api_key.is_empty())
                .then_some(cfg.api_key.clone())
                .into_iter()
                .collect(),
            model: cfg.model.clone(),
            display_label: None,
            probe_timeout_ms: 800,
        };
        Ok(Self {
            client,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key: cfg.api_key.clone(),
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            anthropic: false,
            routes: Arc::new(Mutex::new(vec![initial])),
            active_route: Arc::new(Mutex::new(0)),
            active_key_indices: Arc::new(Mutex::new(vec![0])),
            rate_limits: Arc::new(Mutex::new(RateLimitSnapshot::default())),
        })
    }

    /// Configure an automatic ordered route chain for inference requests.
    pub fn configure_routes(&mut self, routes: Vec<CandidateProvider>) {
        if routes.is_empty() {
            return;
        }
        if let Ok(mut configured) = self.routes.lock() {
            if let Ok(mut key_indices) = self.active_key_indices.lock() {
                key_indices.resize(routes.len(), 0);
                key_indices.truncate(routes.len());
            }
            *configured = routes;
        }
        if let Ok(mut active) = self.active_route.lock() {
            *active = 0;
        }
    }

    /// Synchronize the active route and key index after startup probing.
    pub fn sync_active_route(&self, base_url: &str, key_index: usize) {
        let target = base_url.trim_end_matches('/');
        if let Ok(routes) = self.routes.lock() {
            if let Some(index) = routes.iter().position(|r| r.base_url == target) {
                self.activate_route(index);
                let bounded = key_index.min(routes[index].api_keys.len().saturating_sub(1));
                self.activate_key(index, bounded);
            }
        }
    }

    /// Pin the client to one route, disabling automatic failover.
    pub fn set_single_route(&mut self, route: CandidateProvider) {
        self.configure_routes(vec![route]);
        self.base_url = self
            .routes
            .lock()
            .ok()
            .and_then(|routes| routes.first().map(|route| route.base_url.clone()))
            .unwrap_or_else(|| self.base_url.clone());
        self.api_key = self
            .routes
            .lock()
            .ok()
            .and_then(|routes| routes.first().map(|route| route.api_key.clone()))
            .unwrap_or_else(|| self.api_key.clone());
        self.model = self
            .routes
            .lock()
            .ok()
            .and_then(|routes| routes.first().map(|route| route.model.clone()))
            .unwrap_or_else(|| self.model.clone());
        self.anthropic = self
            .routes
            .lock()
            .ok()
            .and_then(|routes| routes.first().map(|route| route.label == "Anthropic"))
            .unwrap_or(false);
    }

    fn ordered_routes(&self) -> Vec<(usize, CandidateProvider)> {
        let routes = self
            .routes
            .lock()
            .map(|routes| routes.clone())
            .unwrap_or_default();
        if routes.len() < 2 {
            return routes.into_iter().enumerate().collect();
        }
        let active = self.active_route.lock().map(|index| *index).unwrap_or(0);
        let active = active.min(routes.len() - 1);
        (0..routes.len())
            .map(|offset| {
                let index = (active + offset) % routes.len();
                (index, routes[index].clone())
            })
            .collect()
    }

    fn activate_route(&self, index: usize) {
        if let Ok(mut active) = self.active_route.lock() {
            *active = index;
        }
    }

    fn activate_key(&self, route_index: usize, key_index: usize) {
        if let Ok(mut indices) = self.active_key_indices.lock() {
            if let Some(active) = indices.get_mut(route_index) {
                *active = key_index;
            }
        }
    }

    fn preferred_key_index(&self, route_index: usize, key_count: usize) -> usize {
        self.active_key_indices
            .lock()
            .ok()
            .and_then(|indices| indices.get(route_index).copied())
            .unwrap_or(0)
            .min(key_count.saturating_sub(1))
    }

    fn ordered_keys(&self, route_index: usize, route: &CandidateProvider) -> Vec<(usize, String)> {
        let keys = if route.api_keys.is_empty() {
            vec![route.api_key.clone()]
        } else {
            route.api_keys.clone()
        };
        let first = self.preferred_key_index(route_index, keys.len());
        (0..keys.len())
            .map(|offset| {
                let index = (first + offset) % keys.len();
                (index, keys[index].clone())
            })
            .collect()
    }

    pub fn update_model(&mut self, model: String) {
        self.model = model.clone();
        let active = self.active_route.lock().map(|index| *index).unwrap_or(0);
        if let Ok(mut routes) = self.routes.lock() {
            for (index, route) in routes.iter_mut().enumerate() {
                if index == active
                    || route.label == crate::config::PULSE_API_LABEL
                    || route.label == "fallback-ip"
                {
                    route.model = model.clone();
                }
            }
        }
    }

    pub fn update_generation_settings(
        &mut self,
        temperature: Option<f32>,
        max_tokens: Option<u32>,
    ) {
        self.temperature = temperature;
        self.max_tokens = max_tokens;
    }

    pub fn active_route(&self) -> Option<CandidateProvider> {
        let routes = self.routes.lock().ok()?;
        let index = *self.active_route.lock().ok()?;
        routes.get(index).cloned()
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

    fn update_rate_limits(&self, headers: &reqwest::header::HeaderMap) {
        if let Ok(mut state) = self.rate_limits.lock() {
            state.update(headers);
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
        let is_remote = self.base_url.starts_with("https://")
            || (!self.base_url.contains("127.0.0.1") && !self.base_url.contains("localhost"));
        let timeout_dur = if is_remote {
            Duration::from_secs(12)
        } else {
            Duration::from_millis(800)
        };
        for attempt in 0..=2 {
            let fut = with_auth(
                self.client.get(self.models_url()),
                self.anthropic,
                &self.api_key,
            )
            .send();
            match tokio::time::timeout(timeout_dur, fut).await {
                Ok(Ok(resp)) => {
                    let status = resp.status().as_u16();
                    if resp.status().is_success() {
                        return Ok(format!("online ({status})"));
                    } else if matches!(status, 502 | 503 | 504) && attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                        continue;
                    } else {
                        return Ok(format!("reachable ({status})"));
                    }
                }
                Ok(Err(_)) if attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                }
                Ok(Err(e)) => return Err(anyhow!("endpoint unreachable: {e}")),
                Err(_) if attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                }
                Err(_) => return Err(anyhow!("endpoint timed out")),
            }
        }
        Err(anyhow!("endpoint unreachable"))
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
        let mut response = None;
        let mut active_anthropic = false;
        'routes: for (index, route) in self.ordered_routes() {
            let anthropic = route.provider_is_anthropic();
            let chat_url = route.chat_url(anthropic);
            let keys = self.ordered_keys(index, &route);
            let key_count = keys.len();
            let mut connection_failed = false;
            for (key_offset, (key_index, api_key)) in keys.into_iter().enumerate() {
                for attempt in 0..=2 {
                    let payload = if anthropic {
                        let mut payload = anthropic_payload(
                            &route.model,
                            &messages,
                            Some(&tools),
                            true,
                            self.max_tokens,
                        )?;
                        if let Some(temperature) = self.temperature {
                            payload["temperature"] = json!(temperature);
                        }
                        payload
                    } else {
                        let mut payload = json!({
                            "model": route.model,
                            "messages": messages,
                            "stream": true,
                            "stream_options": { "include_usage": true },
                        });
                        if !tools.is_empty() {
                            payload["tools"] = serde_json::to_value(&tools)?;
                            payload["tool_choice"] = json!("auto");
                        }
                        apply_generation_settings(&mut payload, self.temperature, self.max_tokens);
                        payload
                    };
                    let request = inference_request(&self.client, &chat_url, &api_key, anthropic)
                        .json(&payload);
                    match request.send().await {
                        Ok(resp) if resp.status().is_success() => {
                            self.activate_route(index);
                            self.activate_key(index, key_index);
                            self.update_rate_limits(resp.headers());
                            response = Some(resp);
                            active_anthropic = anthropic;
                            break 'routes;
                        }
                        Ok(resp) => {
                            let status = resp.status().as_u16();
                            // If the gateway returns 400/404 for an unsupported model ID on Pulse API,
                            // automatically retry once with "auto" before failing over to other providers.
                            if matches!(status, 400 | 404)
                                && !anthropic
                                && route.model != "auto"
                                && (route.label == crate::config::PULSE_API_LABEL
                                    || route.label == "fallback-ip")
                            {
                                let mut auto_payload = payload.clone();
                                auto_payload["model"] = json!("auto");
                                let auto_req =
                                    inference_request(&self.client, &chat_url, &api_key, false)
                                        .json(&auto_payload);
                                if let Ok(auto_resp) = auto_req.send().await {
                                    if auto_resp.status().is_success() {
                                        self.activate_route(index);
                                        self.activate_key(index, key_index);
                                        self.update_rate_limits(auto_resp.headers());
                                        response = Some(auto_resp);
                                        active_anthropic = false;
                                        break 'routes;
                                    }
                                }
                            }
                            if should_rotate_key(status) && key_offset + 1 < key_count {
                                break;
                            }
                            if matches!(status, 502 | 503 | 504) && attempt < 2 {
                                tokio::time::sleep(Duration::from_millis(500 * (attempt + 1)))
                                    .await;
                                continue;
                            }
                            break;
                        }
                        Err(ref err) if !err.is_timeout() && attempt < 2 => {
                            tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                        }
                        Err(_) => {
                            connection_failed = true;
                            break;
                        }
                    }
                }
                if connection_failed {
                    break;
                }
            }
        }
        let resp = response.ok_or_else(|| anyhow!("all configured inference routes failed"))?;

        let (tx, rx) = mpsc::unbounded_channel();
        let anthropic_stream = active_anthropic;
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
        let mut response = None;
        let mut active_anthropic = false;
        'routes: for (index, route) in self.ordered_routes() {
            let anthropic = route.provider_is_anthropic();
            let chat_url = route.chat_url(anthropic);
            let keys = self.ordered_keys(index, &route);
            let key_count = keys.len();
            let mut connection_failed = false;
            for (key_offset, (key_index, api_key)) in keys.into_iter().enumerate() {
                let payload = if anthropic {
                    let mut payload =
                        anthropic_payload(&route.model, messages, tools, false, self.max_tokens)?;
                    if let Some(temperature) = self.temperature {
                        payload["temperature"] = json!(temperature);
                    }
                    payload
                } else {
                    let mut payload = json!({
                        "model": route.model,
                        "messages": messages,
                        "stream": false,
                    });
                    if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
                        payload["tools"] = serde_json::to_value(tools)?;
                        payload["tool_choice"] = json!("auto");
                    }
                    apply_generation_settings(&mut payload, self.temperature, self.max_tokens);
                    payload
                };
                for attempt in 0..=2 {
                    let request = inference_request(&self.client, &chat_url, &api_key, anthropic)
                        .json(&payload);
                    match request.send().await {
                        Ok(resp) if resp.status().is_success() => {
                            self.activate_route(index);
                            self.activate_key(index, key_index);
                            self.update_rate_limits(resp.headers());
                            response = Some(resp);
                            active_anthropic = anthropic;
                            break 'routes;
                        }
                        Ok(resp) => {
                            let status = resp.status().as_u16();
                            // If the gateway returns 400/404 for an unsupported model ID on Pulse API,
                            // automatically retry once with "auto" before failing over to other providers.
                            if matches!(status, 400 | 404)
                                && !anthropic
                                && route.model != "auto"
                                && (route.label == crate::config::PULSE_API_LABEL
                                    || route.label == "fallback-ip")
                            {
                                let mut auto_payload = payload.clone();
                                auto_payload["model"] = json!("auto");
                                let auto_req =
                                    inference_request(&self.client, &chat_url, &api_key, false)
                                        .json(&auto_payload);
                                if let Ok(auto_resp) = auto_req.send().await {
                                    if auto_resp.status().is_success() {
                                        self.activate_route(index);
                                        self.activate_key(index, key_index);
                                        self.update_rate_limits(auto_resp.headers());
                                        response = Some(auto_resp);
                                        active_anthropic = false;
                                        break 'routes;
                                    }
                                }
                            }
                            if should_rotate_key(status) && key_offset + 1 < key_count {
                                break;
                            }
                            if matches!(status, 502 | 503 | 504) && attempt < 2 {
                                tokio::time::sleep(Duration::from_millis(500 * (attempt + 1)))
                                    .await;
                                continue;
                            }
                            break;
                        }
                        Err(ref err) if !err.is_timeout() && attempt < 2 => {
                            tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                        }
                        Err(_) => {
                            connection_failed = true;
                            break;
                        }
                    }
                }
                if connection_failed {
                    break;
                }
            }
        }
        let resp = response.ok_or_else(|| anyhow!("all configured inference routes failed"))?;
        let body = resp.text().await.unwrap_or_default();

        let v: Value = serde_json::from_str(&body)
            .with_context(|| format!("malformed response: {}", truncate(&body, 400)))?;

        if active_anthropic {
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

impl CandidateProvider {
    fn provider_is_anthropic(&self) -> bool {
        self.label.eq_ignore_ascii_case("anthropic") || self.base_url.contains("api.anthropic.com")
    }

    fn chat_url(&self, anthropic: bool) -> String {
        let suffix = if anthropic {
            "messages"
        } else {
            "chat/completions"
        };
        format!("{}/{suffix}", self.base_url.trim_end_matches('/'))
    }
}

fn inference_request(
    client: &Client,
    url: &str,
    api_key: &str,
    anthropic: bool,
) -> reqwest::RequestBuilder {
    with_auth(client.post(url), anthropic, api_key)
}

fn apply_generation_settings(
    payload: &mut Value,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
) {
    if let Some(temperature) = temperature {
        payload["temperature"] = json!(temperature);
    }
    if let Some(max_tokens) = max_tokens {
        payload["max_tokens"] = json!(max_tokens);
    }
}

fn should_rotate_key(status: u16) -> bool {
    matches!(status, 401 | 403 | 429) || (500..600).contains(&status)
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
    max_tokens: Option<u32>,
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
        "max_tokens": max_tokens.unwrap_or(8192),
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
#[allow(dead_code)]
pub async fn list_models(client: &ApiClient) -> Result<BTreeMap<String, String>> {
    let resp = with_auth(
        client.client.get(client.models_url()),
        client.anthropic,
        &client.api_key,
    )
    .send()
    .await?
    .error_for_status()?;
    let body: Value = resp.json().await?;
    let mut out = BTreeMap::new();
    if let Some(arr) = body.get("data").and_then(Value::as_array) {
        for m in arr {
            if m.get("available").and_then(Value::as_bool) != Some(true) {
                continue;
            }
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
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_config(base_url: String) -> AppConfig {
        AppConfig {
            api_key: String::new(),
            base_url: base_url.clone(),
            model: "test-model".to_string(),
            primary_api_key: String::new(),
            primary_base_url: base_url,
            primary_model: "test-model".to_string(),
            settings: crate::config::Settings::default(),
            temperature: None,
            max_tokens: None,
            vibe: false,
            project_root: PathBuf::from("."),
            request_timeout: 5,
            auto_fallback: true,
            max_read_bytes: 1024,
            price_in: 0.0,
            price_out: 0.0,
            theme: "Electric Cyan".to_string(),
        }
    }

    #[test]
    fn automatic_routes_always_start_with_the_primary_gateway() {
        let primary = "http://127.0.0.1:31415/v1".to_string();
        let backup = "http://127.0.0.1:11434/v1".to_string();
        let mut client = ApiClient::new(&test_config(backup.clone())).unwrap();
        client.configure_routes(vec![
            CandidateProvider {
                label: "auto (local)",
                base_url: primary.clone(),
                api_key: String::new(),
                api_keys: Vec::new(),
                model: "auto".to_string(),
                display_label: None,
                probe_timeout_ms: 800,
            },
            CandidateProvider {
                label: "fallback-ip",
                base_url: backup,
                api_key: String::new(),
                api_keys: Vec::new(),
                model: "auto".to_string(),
                display_label: None,
                probe_timeout_ms: 800,
            },
        ]);
        assert_eq!(client.active_route().unwrap().base_url, primary);
    }

    #[tokio::test]
    async fn completion_fails_over_and_remembers_the_working_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backup_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_url = format!("http://{}/v1", primary_listener.local_addr().unwrap());
        drop(primary_listener);

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let mut client = ApiClient::new(&test_config(primary_url.clone())).unwrap();
        client.configure_routes(vec![
            CandidateProvider {
                label: "auto (local)",
                base_url: primary_url,
                api_key: String::new(),
                api_keys: Vec::new(),
                model: "test-model".to_string(),
                display_label: None,
                probe_timeout_ms: 800,
            },
            CandidateProvider {
                label: "fallback-ip",
                base_url: backup_url.clone(),
                api_key: String::new(),
                api_keys: Vec::new(),
                model: "test-model".to_string(),
                display_label: None,
                probe_timeout_ms: 800,
            },
        ]);
        let (message, _) = client
            .complete_chat(&[Message::user("hello")], None)
            .await
            .unwrap();
        assert_eq!(message.content.as_deref(), Some("ok"));
        assert_eq!(client.active_route().unwrap().base_url, backup_url);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn completion_rotates_keys_within_a_provider_and_remembers_the_healthy_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut observed_keys = Vec::new();
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(count, 0);
                    request.extend_from_slice(&chunk[..count]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|length| length.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        if let Some(key) = headers.lines().find_map(|line| {
                            line.to_ascii_lowercase()
                                .starts_with("authorization: bearer ")
                                .then(|| line["authorization: bearer ".len()..].to_string())
                        }) {
                            observed_keys.push(key);
                        }
                        break;
                    }
                }

                let (status, body) = if attempt == 0 {
                    ("429 Too Many Requests", r#"{"error":"quota"}"#)
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            observed_keys
        });

        let mut client = ApiClient::new(&test_config(base_url.clone())).unwrap();
        client.configure_routes(vec![CandidateProvider {
            label: "OpenAI",
            base_url,
            api_key: "key-one".to_string(),
            api_keys: vec!["key-one".to_string(), "key-two".to_string()],
            model: "test-model".to_string(),
            display_label: Some("Test provider".to_string()),
            probe_timeout_ms: 800,
        }]);
        let (message, _) = client
            .complete_chat(&[Message::user("hello")], None)
            .await
            .unwrap();
        assert_eq!(message.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), ["key-one", "key-two"]);
        assert_eq!(client.preferred_key_index(0, 2), 1);
    }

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
        let payload = anthropic_payload("claude-sonnet-4-5", &messages, Some(&tools), true, None)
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

    #[tokio::test]
    async fn unsupported_model_retries_with_auto_on_pulse_api() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requested_models = Vec::new();
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let body = String::from_utf8_lossy(&request[pos + 4..]);
                        if let Ok(val) = serde_json::from_str::<Value>(&body) {
                            if let Some(m) = val.get("model").and_then(|v| v.as_str()) {
                                requested_models.push(m.to_string());
                                break;
                            }
                        }
                    }
                }
                let (status, body) = if attempt == 0 {
                    ("400 Bad Request", r#"{"error":"unsupported model"}"#)
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"role":"assistant","content":"auto-success"}}]}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requested_models
        });

        let mut client = ApiClient::new(&test_config(base_url.clone())).unwrap();
        client.configure_routes(vec![CandidateProvider {
            label: crate::config::PULSE_API_LABEL,
            base_url,
            api_key: "test-key".to_string(),
            api_keys: vec!["test-key".to_string()],
            model: "non-existent-model".to_string(),
            display_label: None,
            probe_timeout_ms: 800,
        }]);
        let (message, _) = client
            .complete_chat(&[Message::user("hello")], None)
            .await
            .unwrap();
        assert_eq!(message.content.as_deref(), Some("auto-success"));
        assert_eq!(server.await.unwrap(), ["non-existent-model", "auto"]);
    }

    #[tokio::test]
    async fn pulse_api_fails_over_to_gemini_multi_key_and_remembers_working_key() {
        let pulse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pulse_url = format!("http://{}/v1", pulse_listener.local_addr().unwrap());
        let gemini_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gemini_url = format!("http://{}/v1", gemini_listener.local_addr().unwrap());

        let pulse_server = tokio::spawn(async move {
            let (mut socket, _) = pulse_listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let body = r#"{"error":"unauthorized"}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let gemini_server = tokio::spawn(async move {
            let mut observed_keys = Vec::new();
            // Turn 1: Key #1 -> 429, Key #2 -> 403, Key #3 -> 200
            // Turn 2: Key #3 directly -> 200 (4 requests total)
            for attempt in 0..4 {
                let (mut socket, _) = gemini_listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(count, 0);
                    request.extend_from_slice(&chunk[..count]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|length| length.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        if let Some(key) = headers.lines().find_map(|line| {
                            line.to_ascii_lowercase()
                                .starts_with("authorization: bearer ")
                                .then(|| line["authorization: bearer ".len()..].to_string())
                        }) {
                            observed_keys.push(key);
                        }
                        break;
                    }
                }
                let (status, body) = match attempt {
                    0 => ("429 Too Many Requests", r#"{"error":"rate_limit"}"#),
                    1 => ("403 Forbidden", r#"{"error":"forbidden"}"#),
                    _ => (
                        "200 OK",
                        r#"{"choices":[{"message":{"role":"assistant","content":"gemini-ok"}}]}"#,
                    ),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            observed_keys
        });

        let mut client = ApiClient::new(&test_config(pulse_url.clone())).unwrap();
        client.configure_routes(vec![
            CandidateProvider {
                label: crate::config::PULSE_API_LABEL,
                base_url: pulse_url,
                api_key: "pulse-stale-key".to_string(),
                api_keys: vec!["pulse-stale-key".to_string()],
                model: "auto".to_string(),
                display_label: Some(crate::config::PULSE_API_LABEL.to_string()),
                probe_timeout_ms: 800,
            },
            CandidateProvider {
                label: "Google Gemini",
                base_url: gemini_url.clone(),
                api_key: "AIzaKey1".to_string(),
                api_keys: vec![
                    "AIzaKey1".to_string(),
                    "AIzaKey2".to_string(),
                    "AIzaKey3".to_string(),
                ],
                model: crate::config::GEMINI_MODEL.to_string(),
                display_label: Some("Google Gemini".to_string()),
                probe_timeout_ms: 800,
            },
        ]);

        let (msg1, _) = client
            .complete_chat(&[Message::user("turn 1")], None)
            .await
            .unwrap();
        assert_eq!(msg1.content.as_deref(), Some("gemini-ok"));
        assert_eq!(client.active_route().unwrap().base_url, gemini_url);
        assert_eq!(client.preferred_key_index(1, 3), 2);

        // Second turn goes straight to Gemini Key #3 without hitting Pulse API or Key #1/#2 again
        let (msg2, _) = client
            .complete_chat(&[Message::user("turn 2")], None)
            .await
            .unwrap();
        assert_eq!(msg2.content.as_deref(), Some("gemini-ok"));

        pulse_server.await.unwrap();
        assert_eq!(
            gemini_server.await.unwrap(),
            ["AIzaKey1", "AIzaKey2", "AIzaKey3", "AIzaKey3"]
        );
    }
}
