//! # Pulse — LLM transport layer
//!
//! The OpenAI-compatible `/v1/chat/completions` wire model lives here:
//!
//! * [`Message`] / [`ToolCall`] — the conversation model.
//! * [`ToolDefinition`] — JSON-schema tool catalogue entries.
//! * [`StreamEvent`] — incremental deltas surfaced by the client.
//! * [`parse_tool_arguments`] — self-healing JSON parser for truncated arguments.
//! * [`client::ApiClient`] — the streaming + non-streaming HTTP client.

pub mod client;
pub mod provider;

#[allow(unused_imports)]
pub use client::{list_models, ApiClient};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Conversation model
// ---------------------------------------------------------------------------

fn default_tool_type() -> String {
    "function".to_string()
}

/// A single function invocation requested by the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

/// Native OpenAI tool-call envelope (`tool_calls[]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_tool_type")]
    pub tool_type: String,
    pub function: FunctionCall,
}

/// One entry of the conversation history.
///
/// `content` is optional because assistant turns that only request tools carry
/// a `null` content field in the wire format.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(content.into()),
            ..Default::default()
        }
    }

    /// Assistant turn carrying zero or more tool calls.
    pub fn assistant_with_tools(content: Option<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.filter(|c| !c.trim().is_empty()),
            tool_calls: if calls.is_empty() { None } else { Some(calls) },
            tool_call_id: None,
        }
    }

    /// The result of executing a tool, correlated by `tool_call_id`.
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
        }
    }

    /// Rough byte weight used by the context-pressure heuristic.
    pub fn weight(&self) -> usize {
        self.content.as_ref().map(|c| c.len()).unwrap_or(0)
            + self
                .tool_calls
                .as_ref()
                .map(|calls| calls.iter().map(|c| c.function.arguments.len() + 32).sum())
                .unwrap_or(0)
            + 12
    }
}

// ---------------------------------------------------------------------------
// Tool schema
// ---------------------------------------------------------------------------

/// JSON-schema description of a callable tool, sent as `tools[]`.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolDefinition {
    pub fn new(name: &str, description: &str, parameters: Value) -> Self {
        Self {
            tool_type: "function".into(),
            function: ToolFunction {
                name: name.to_string(),
                description: description.to_string(),
                parameters,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Usage accounting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

impl Usage {
    pub fn merge(&mut self, other: Usage) {
        if other.prompt_tokens > 0 {
            self.prompt_tokens = other.prompt_tokens;
        }
        if other.completion_tokens > 0 {
            self.completion_tokens = other.completion_tokens;
        }
        if other.total_tokens > 0 {
            self.total_tokens = other.total_tokens;
        } else if other.prompt_tokens > 0 || other.completion_tokens > 0 {
            self.total_tokens = self.prompt_tokens.saturating_add(self.completion_tokens);
        }
    }
}

/// Parse the `usage` object of a completion frame.
pub fn parse_usage(v: &Value) -> Usage {
    Usage {
        prompt_tokens: v.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
        completion_tokens: v
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        total_tokens: v.get("total_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
    }
}

/// Cheap heuristic used when the router does not report usage.
pub fn estimate_tokens(text: &str) -> u32 {
    ((text.chars().count() as f64 / 4.0).ceil() as u32).max(1)
}

// ---------------------------------------------------------------------------
// Streaming events
// ---------------------------------------------------------------------------

/// Incremental deltas surfaced by [`ApiClient::stream_chat`].
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A chunk of assistant prose.
    Content(String),
    /// A fragment of a tool call; fragments must be concatenated per `index`.
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    /// Cumulative token accounting (sent last by compliant routers).
    Usage(Usage),
    /// Terminal sentinel (`data: [DONE]` or clean EOF).
    Done,
    /// Transport or protocol failure mid-stream.
    Error(String),
}

// ---------------------------------------------------------------------------
// Self-healing JSON for tool arguments
// ---------------------------------------------------------------------------

/// Parse a model-supplied argument blob, repairing the common truncation
/// patterns produced by streamed tool calls.
///
/// Strategy: strip markdown fences → try strict parse → try structural repair
/// (close unterminated strings, balance braces/brackets, drop trailing commas).
pub fn parse_tool_arguments(raw: &str) -> Value {
    let cleaned = strip_code_fence(raw);
    if cleaned.is_empty() {
        return json!({});
    }
    if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
        return v;
    }
    let repaired = repair_json(&cleaned);
    match serde_json::from_str::<Value>(&repaired) {
        Ok(v) => v,
        Err(_) => json!({ "_unparsed_arguments": cleaned }),
    }
}

fn strip_code_fence(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.strip_prefix("json").unwrap_or(rest);
        return rest.trim_end_matches("```").trim().to_string();
    }
    t.to_string()
}

fn repair_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut in_string = false;
    let mut escaped = false;
    let mut stack: Vec<char> = Vec::new();

    for c in s.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' => {
                stack.push('}');
                out.push(c);
            }
            '[' => {
                stack.push(']');
                out.push(c);
            }
            '}' | ']' => {
                stack.pop();
                drop_trailing_comma(&mut out);
                drop_trailing_ws(&mut out);
                out.push(c);
            }
            _ => out.push(c),
        }
    }

    if in_string {
        out.push('"');
    }

    // Close any structures the truncated stream left open.
    while let Some(closer) = stack.pop() {
        drop_trailing_comma(&mut out);
        drop_trailing_ws(&mut out);
        out.push(closer);
    }

    // Drop a stray comma on the top-level payload (e.g. `{...},`).
    drop_trailing_comma(&mut out);
    drop_trailing_ws(&mut out);

    out
}

fn drop_trailing_ws(s: &mut String) {
    let end = s.trim_end().len();
    s.truncate(end);
}

fn drop_trailing_comma(s: &mut String) {
    drop_trailing_ws(s);
    if s.ends_with(',') {
        s.pop();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Cap a string for display / logging.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{head}… (truncated, {} chars total)", s.chars().count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_truncated_arguments() {
        let v = parse_tool_arguments(r#"{"path": "src/main.rs", "content": "fn main() {"#);
        assert_eq!(v["path"], "src/main.rs");
        assert_eq!(v["content"], "fn main() {");
    }

    #[test]
    fn repairs_nested_and_trailing_comma() {
        let v = parse_tool_arguments(r#"{"a":[1,2,3],"b":{"c":1,}"#);
        assert_eq!(v["a"][2], 3);
        assert_eq!(v["b"]["c"], 1);
    }

    #[test]
    fn strips_markdown_fence() {
        let v = parse_tool_arguments("```json\n{\"path\":\"a.txt\"}\n```");
        assert_eq!(v["path"], "a.txt");
    }

    #[test]
    fn escapes_are_respected() {
        let v = parse_tool_arguments(r#"{"s":"he said \"hi\" \\ "}"#);
        assert!(v["s"].as_str().unwrap().contains("hi"));
    }
}
