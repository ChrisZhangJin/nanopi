//! Proof of an append against the actual provider request body, not a provider ID.

use std::sync::Mutex;

use ring::digest::{Context as Hash, Digest, SHA256};
use serde_json::Value;

use crate::agent::context::{AssistantBlock, ContentBlock, Context, ContextMessage};

/// Compare the serialized request after removing exactly one appended user
/// message. Do not normalize cache markers or any other wire field.
pub fn same_prefix_append(before: &Value, after: &Value) -> bool {
    let Some(len) = before
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::len)
    else {
        return false;
    };
    let mut prefix = after.clone();
    let Some(messages) = prefix.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    if messages.len().checked_sub(len) != Some(1) || messages[len]["role"] != "user" {
        return false;
    }
    messages.pop();
    serde_json::to_vec(before)
        .ok()
        .zip(serde_json::to_vec(&prefix).ok())
        .is_some_and(|(a, b)| a == b)
}

/// Keep only a digest of the last successful ordinary request on this
/// instance. Include route and credentials, which callers can replace.
#[derive(Default)]
pub(crate) struct ObservedPrefix(Mutex<Option<(usize, Digest)>>);

fn fingerprint(route: (&str, &str), body: &Value) -> Option<Digest> {
    let mut hash = Hash::new(&SHA256);
    hash.update(&serde_json::to_vec(&route).ok()?);
    hash.update(&serde_json::to_vec(body).ok()?);
    Some(hash.finish())
}

impl ObservedPrefix {
    pub(crate) fn record(&self, route: (&str, &str), body: &Value) {
        let observation = body["messages"].as_array().and_then(|messages| {
            messages.iter().any(|m| m["role"] == "user").then_some(())?;
            Some((messages.len(), fingerprint(route, body)?))
        });
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = observation;
    }

    pub(crate) fn checked_append(
        &self,
        route: (&str, &str),
        ctx: &Context,
        instruction: &str,
        render: impl Fn(&Context) -> Value,
    ) -> Option<Value> {
        // A new user turn after plain assistant text is legal on both APIs.
        // Images have no conservative byte-based input token bound.
        let ContextMessage::Assistant { content } = ctx.messages.last()? else {
            return None;
        };
        if instruction.trim().is_empty()
            || content.is_empty()
            || !content
                .iter()
                .all(|b| matches!(b, AssistantBlock::Text { text } if !text.trim().is_empty()))
            || ctx.messages.iter().any(|m| match m {
                ContextMessage::User { content } => content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Image { .. })),
                ContextMessage::Tool { images, .. } => !images.is_empty(),
                _ => false,
            })
        {
            return None;
        }
        let before = render(ctx);
        {
            let seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let (len, hash) = seen.as_ref()?;
            let mut prefix = before.clone();
            let messages = prefix.get_mut("messages")?.as_array_mut()?;
            if messages.len() < *len {
                return None;
            }
            messages.truncate(*len);
            if fingerprint(route, &prefix)?.as_ref() != hash.as_ref() {
                return None;
            }
        }
        let mut appended = ctx.clone();
        appended.push_user_text(instruction);
        let body = render(&appended);
        // An unknown output limit is not safe. Use bytes instead of
        // chars/4, plus existing headroom for provider framing and tools.
        let window = u64::from(crate::models::context_window(body["model"].as_str()?)?);
        let output = body
            .get("max_completion_tokens")
            .or_else(|| body.get("max_tokens"))?
            .as_u64()?;
        let bytes = u64::try_from(serde_json::to_vec(&body).ok()?.len()).ok()?;
        let total = bytes
            .checked_add(output)?
            .checked_add(u64::from(crate::agent::compact::RESERVE_TOKENS))?;
        (total < window && same_prefix_append(&before, &body)).then_some(body)
    }
}

#[cfg(test)]
mod tests;
