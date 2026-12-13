//! Provider-agnostic context types.
//!
//! The agent loop builds a `Context` and hands it to a `Provider`. The
//! provider is responsible for translating to its wire format (OpenAI
//! messages, Anthropic messages, etc.).
//!
//! See `docs/v0.5-research.md` §1.5 for the design.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A complete conversation context (system + messages + tools).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Context {
    /// Optional system prompt. Anthropic uses a top-level field; OpenAI
    /// uses an initial `{role:"system"}` message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,

    #[serde(default)]
    pub messages: Vec<ContextMessage>,

    #[serde(default)]
    pub tools: Vec<ToolSpec>,

    /// Extended-thinking budget level. `None` = off (default). Set by
    /// the `/thinking` slash command. Only Anthropic providers on the
    /// Claude 4.x / 3.7 Sonnet family act on this; others ignore it.
    /// Not persisted to session files — a resume starts back at Off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<crate::agent::thinking::ThinkingLevel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ContextMessage {
    User {
        #[serde(default)]
        content: Vec<ContentBlock>,
    },
    Assistant {
        #[serde(default)]
        content: Vec<AssistantBlock>,
    },
    /// OpenAI tool result (separate role).
    Tool {
        tool_call_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        /// Base64-encoded image blobs the tool wants sent to the
        /// model (typically from `read` on a PNG/JPG). Empty for
        /// text-only tool results, which is the vast majority. When
        /// non-empty and the current model supports vision, the
        /// Anthropic adapter emits a multimodal tool_result with
        /// text + image content blocks.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::tool::ImageAttachment>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
    Image { url: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantBlock {
    Text { text: String },
    Thinking { text: String },
    ToolCall { call: ToolCallBlock },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallBlock {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Tool definition in provider-agnostic form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input parameters.
    pub parameters: Value,
}

impl Context {
    /// Append a user text message. Convenience for the common case.
    pub fn push_user_text(&mut self, text: impl Into<String>) {
        self.messages.push(ContextMessage::User {
            content: vec![ContentBlock::Text { text: text.into() }],
        });
    }

    /// Append an assistant text message.
    pub fn push_assistant_text(&mut self, text: impl Into<String>) {
        self.messages.push(ContextMessage::Assistant {
            content: vec![AssistantBlock::Text { text: text.into() }],
        });
    }

    /// Append a text-only tool result message. Prefer
    /// `push_tool_result_with_images` when the tool returned
    /// multimodal content.
    #[cfg(test)]
    pub fn push_tool_result(
        &mut self,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) {
        self.messages.push(ContextMessage::Tool {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            is_error,
            images: Vec::new(),
        });
    }

    /// Append a tool result carrying image attachments (e.g. `read`
    /// on a PNG). Empty `images` behaves identical to
    /// `push_tool_result`.
    pub fn push_tool_result_with_images(
        &mut self,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
        images: Vec<crate::tool::ImageAttachment>,
    ) {
        self.messages.push(ContextMessage::Tool {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            is_error,
            images,
        });
    }

    /// True when any prior Assistant message already contains a
    /// ToolCall block with this id. Used by `run_turn` to detect
    /// gateway-replayed tool_use ids and rewrite them before push.
    pub fn has_assistant_tool_call_id(&self, id: &str) -> bool {
        self.messages.iter().any(|m| match m {
            ContextMessage::Assistant { content } => content.iter().any(|b| match b {
                AssistantBlock::ToolCall { call } => call.id == id,
                _ => false,
            }),
            _ => false,
        })
    }

    /// Rough size of the context in characters. Used as a proxy for
    /// tokens (chars/4 ≈ tokens for English/code) by the compaction
    /// trigger.
    pub fn estimate_chars(&self) -> usize {
        let mut n = self.system.as_deref().map(|s| s.len()).unwrap_or(0);
        for m in &self.messages {
            match m {
                ContextMessage::User { content } => {
                    for b in content {
                        if let ContentBlock::Text { text } = b {
                            n += text.len();
                        }
                    }
                }
                ContextMessage::Assistant { content } => {
                    for b in content {
                        match b {
                            AssistantBlock::Text { text } | AssistantBlock::Thinking { text } => {
                                n += text.len();
                            }
                            AssistantBlock::ToolCall { call } => {
                                n += call.name.len();
                                n += call.arguments.to_string().len();
                            }
                        }
                    }
                }
                ContextMessage::Tool { content, .. } => n += content.len(),
            }
        }
        n
    }

    /// Flatten a message range to a plain-text transcript for the
    /// summarization prompt. Roles are labeled; tool_calls and
    /// tool_results are rendered inline.
    pub fn flatten_range(&self, start: usize, end: usize) -> String {
        let mut out = String::new();
        for m in &self.messages[start..end] {
            match m {
                ContextMessage::User { content } => {
                    out.push_str("USER: ");
                    for b in content {
                        if let ContentBlock::Text { text } = b {
                            out.push_str(text);
                        }
                    }
                    out.push('\n');
                }
                ContextMessage::Assistant { content } => {
                    out.push_str("ASSISTANT: ");
                    for b in content {
                        match b {
                            AssistantBlock::Text { text } => out.push_str(text),
                            AssistantBlock::Thinking { .. } => {}
                            AssistantBlock::ToolCall { call } => {
                                out.push_str(&format!(
                                    "[tool_call {}({})]",
                                    call.name, call.arguments
                                ));
                            }
                        }
                    }
                    out.push('\n');
                }
                ContextMessage::Tool {
                    content, is_error, ..
                } => {
                    out.push_str(if *is_error { "TOOL_ERROR: " } else { "TOOL: " });
                    out.push_str(content);
                    out.push('\n');
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
