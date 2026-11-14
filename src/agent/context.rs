//! # Pulse — context window, token accounting & conversation history
//!
//! [`Conversation`] owns the message vector and everything derived from it:
//! byte weight, approximate token pressure, headroom, transcript rendering and
//! compaction. Keeping this out of the agent loop means the loop itself only
//! has to reason about *what to do next*, never about bookkeeping.

use crate::api::{truncate, Message, Usage};

/// Conservative context window (tokens) used for the pressure gauge.
///
/// Routers towards `auto` may pick models with far larger windows, so this is
/// only a display heuristic — never a hard truncation limit.
pub const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// Best-known context-window size for the active model, used only for display.
pub fn context_window_for_model(model: &str) -> usize {
    let model = model.to_ascii_lowercase();
    if model.contains("gemini-2") {
        1_000_000
    } else if model.contains("claude") || model.starts_with("o1") || model.starts_with("o3") {
        200_000
    } else if model.contains("gpt-4o") {
        128_000
    } else if model.starts_with("gpt-5") {
        400_000
    } else {
        DEFAULT_CONTEXT_WINDOW
    }
}

/// How many recent user turns are replayed to the router each request.
///
/// The system prompt (which carries the project manifest and tree) is always
/// kept; everything older than the last `N` turns is dropped before the payload
/// is serialised, so request bodies stay small and time-to-first-token stays
/// flat as a session grows.
pub const DEFAULT_HISTORY_TURNS: usize = 16;

/// Rolling per-session counters, surfaced by `/usage` and the exit summary.
#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub turns: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl SessionStats {
    /// Fold one completion's usage into the running totals.
    pub fn record(&mut self, usage: Usage) {
        self.prompt_tokens += usage.prompt_tokens as u64;
        self.completion_tokens += usage.completion_tokens as u64;
    }
}

/// Estimated USD cost of a token pair at the configured per-million rates.
pub fn usage_cost(
    prompt_tokens: u32,
    completion_tokens: u32,
    price_in: f64,
    price_out: f64,
) -> f64 {
    (prompt_tokens as f64 / 1_000_000.0) * price_in
        + (completion_tokens as f64 / 1_000_000.0) * price_out
}

/// The live conversation transcript plus its token accounting.
pub struct Conversation {
    messages: Vec<Message>,
    window: usize,
}

impl Conversation {
    /// Start a conversation seeded with its system prompt.
    pub fn new(system_prompt: impl Into<String>) -> Self {
        Self::with_window(system_prompt, DEFAULT_CONTEXT_WINDOW)
    }

    /// Start a conversation with an explicit token window.
    pub fn with_window(system_prompt: impl Into<String>, window: usize) -> Self {
        Self {
            messages: vec![Message::system(system_prompt)],
            window: window.max(1),
        }
    }

    /// Every message, system prompt first.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// A clone suitable for handing to the transport layer.
    pub fn snapshot(&self) -> Vec<Message> {
        self.messages.clone()
    }

    /// A clone trimmed to the system prompt plus the last `max_turns` user
    /// turns — the payload actually sent to the router.
    ///
    /// The window always begins on a `user` boundary, so assistant `tool_calls`
    /// and their matching `tool` results are never split (splitting them is a
    /// hard API error). Sessions shorter than `max_turns` are returned whole.
    pub fn windowed_snapshot(&self, max_turns: usize) -> Vec<Message> {
        let body = &self.messages[1.min(self.messages.len())..];
        if body.len() <= 1 {
            return self.snapshot();
        }

        // Walk backwards to the start of the `max_turns`-th most recent user
        // turn. If the session has fewer turns, `start` stays at 0.
        let mut start = 0usize;
        let mut seen = 0usize;
        for (i, m) in body.iter().enumerate().rev() {
            if m.role == "user" {
                seen += 1;
                if seen == max_turns.max(1) {
                    start = i;
                    break;
                }
            }
        }
        if start == 0 {
            return self.snapshot();
        }

        let mut out = Vec::with_capacity(body.len() - start + 1);
        out.push(self.messages[0].clone());
        out.extend_from_slice(&body[start..]);
        out
    }

    /// Append a message.
    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Restore a persisted transcript while retaining the current system prompt.
    pub fn restore(&mut self, mut messages: Vec<Message>) {
        let system = self.messages.first().cloned();
        messages.retain(|message| message.role != "system");
        if let Some(system) = system {
            messages.insert(0, system);
        }
        self.messages = messages;
    }

    /// Total message count, including the system prompt.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// True when only the system prompt is present.
    pub fn is_empty(&self) -> bool {
        self.messages.len() <= 1
    }

    /// The assumed token window.
    pub fn window(&self) -> usize {
        self.window
    }

    /// The current system prompt text.
    pub fn system_prompt(&self) -> &str {
        self.messages
            .first()
            .and_then(|m| m.content.as_deref())
            .unwrap_or("")
    }

    /// Replace the system prompt in place (persona / skill / mode changes).
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        let prompt = prompt.into();
        if self.messages.is_empty() {
            self.messages.push(Message::system(prompt));
        } else {
            self.messages[0] = Message::system(prompt);
        }
    }

    /// Drop everything except the system prompt (`/clear`).
    pub fn clear_keeping_system(&mut self) {
        let prompt = self.system_prompt().to_string();
        self.messages.clear();
        self.messages.push(Message::system(prompt));
    }

    /// Rough byte weight of the whole transcript.
    pub fn weight_bytes(&self) -> usize {
        self.messages.iter().map(Message::weight).sum()
    }

    /// Byte weight of the system prompt alone.
    pub fn system_bytes(&self) -> usize {
        self.messages
            .first()
            .and_then(|m| m.content.as_ref())
            .map(String::len)
            .unwrap_or(0)
    }

    /// Bytes contributed by everything after the system prompt.
    pub fn body_bytes(&self) -> usize {
        self.weight_bytes().saturating_sub(self.system_bytes())
    }

    /// Cheap token estimate (≈ 4 bytes/token, matching [`crate::api`]).
    pub fn approx_tokens(&self) -> usize {
        self.weight_bytes() / 4
    }

    /// Estimated tokens still available in the window.
    pub fn headroom_tokens(&self) -> usize {
        self.window.saturating_sub(self.approx_tokens())
    }

    /// Fraction of the window consumed, clamped to `0.0..=1.0`.
    pub fn pressure(&self) -> f64 {
        (self.approx_tokens() as f64 / self.window as f64).clamp(0.0, 1.0)
    }

    /// The non-system transcript, flattened for compaction.
    pub fn transcript(&self) -> String {
        let mut out = String::new();
        for m in self.messages.iter().skip(1) {
            if let Some(text) = &m.content {
                out.push_str(&format!("[{}] {}\n", m.role, truncate(text, 4000)));
            }
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    out.push_str(&format!(
                        "[tool_call] {}({})\n",
                        c.function.name,
                        truncate(&c.function.arguments, 300)
                    ));
                }
            }
        }
        out
    }

    /// A portable markdown transcript, used by `/rename` and `/artifact`.
    pub fn as_markdown(&self) -> String {
        let mut out = String::from("# Pulse session transcript\n\n");
        for m in self.messages.iter().skip(1) {
            let role = match m.role.as_str() {
                "user" => "You",
                "assistant" => "Pulse",
                "tool" => "Tool",
                other => other,
            };
            if let Some(text) = &m.content {
                if !text.trim().is_empty() {
                    out.push_str(&format!("## {role}\n\n{text}\n\n"));
                }
            }
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    out.push_str(&format!(
                        "## Tool call — `{}`\n\n```json\n{}\n```\n\n",
                        c.function.name, c.function.arguments
                    ));
                }
            }
        }
        out
    }

    /// Replace the transcript with a compaction brief. Returns the number of
    /// messages that were discarded.
    pub fn compact(&mut self, brief: &str) -> usize {
        let before = self.messages.len();
        let prompt = self.system_prompt().to_string();
        self.messages.clear();
        self.messages.push(Message::system(prompt));
        self.messages.push(Message::user(format!(
            "[conversation summary — earlier messages were compacted]\n{brief}"
        )));
        self.messages.push(Message::assistant(
            "Understood — I have the compressed context.",
        ));
        before
    }

    /// Content of the most recent assistant prose, used by `/copy`.
    pub fn last_assistant_message(&self) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.as_deref())
            .filter(|c| !c.trim().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_keeps_the_system_prompt() {
        let mut conv = Conversation::new("RULES");
        conv.push(Message::user("hello"));
        conv.push(Message::assistant("hi"));
        conv.clear_keeping_system();
        assert_eq!(conv.len(), 1);
        assert_eq!(conv.system_prompt(), "RULES");
    }

    #[test]
    fn compaction_reports_discarded_messages() {
        let mut conv = Conversation::new("RULES");
        for i in 0..5 {
            conv.push(Message::user(format!("m{i}")));
        }
        let removed = conv.compact("brief");
        assert_eq!(removed, 6);
        assert_eq!(conv.len(), 3);
        assert_eq!(conv.system_prompt(), "RULES");
    }

    #[test]
    fn pressure_is_clamped_and_headroom_is_saturating() {
        let mut conv = Conversation::with_window("RULES", 10);
        conv.push(Message::user("x".repeat(400)));
        assert!(conv.pressure() <= 1.0);
        assert!(conv.pressure() > 0.0);
        assert_eq!(conv.headroom_tokens(), 0);
    }

    #[test]
    fn context_window_uses_active_model_family() {
        assert_eq!(context_window_for_model("gpt-4o-mini"), 128_000);
        assert_eq!(context_window_for_model("claude-sonnet-4-5"), 200_000);
        assert_eq!(context_window_for_model("gemini-2.5-pro"), 1_000_000);
    }
}
