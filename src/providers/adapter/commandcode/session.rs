//! The `CommandCode-Session-Id` header: required by the Provider API since
//! 2026-12-23, one stable value per conversation.
//! See https://commandcode.ai/docs/provider#session-id

use axum::http::HeaderMap;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const SESSION_HEADER: &str = "commandcode-session-id";

/// Session headers coding agents already send, in the order Command Code
/// itself checks them.
const CLIENT_SESSION_HEADERS: [&str; 8] = [
    SESSION_HEADER,
    "x-claude-code-session-id",
    "session-id",
    "session_id",
    "x-session-affinity",
    "x-deepseek-harness-session-id",
    "agent-session-id",
    "x-session-id",
];

/// The caller's own conversation id, if their client sent a usable one.
pub fn client_session_id(headers: &HeaderMap) -> Option<String> {
    CLIENT_SESSION_HEADERS.iter().find_map(|name| {
        let value = headers.get(*name)?.to_str().ok()?.trim();
        (!value.is_empty() && value.len() <= 256).then(|| value.to_string())
    })
}

/// The id to send upstream: the client's header, else one derived from what
/// stays identical on every turn of a conversation - the body's
/// `prompt_cache_key`, or the system prompt plus the first user message.
/// `scope` (the caller id) keeps two callers' derived ids apart.
pub(super) fn session_id(client: Option<&str>, body: &Value, scope: &str) -> String {
    if let Some(id) = client {
        return id.to_string();
    }
    let mut h = Sha256::new();
    h.update(scope.as_bytes());
    h.update(b"|");
    match body["prompt_cache_key"].as_str().filter(|k| !k.is_empty()) {
        Some(key) => h.update(key.as_bytes()),
        None => {
            let messages = body["messages"].as_array();
            let first = |roles: &[&str]| {
                messages?
                    .iter()
                    .find(|m| m["role"].as_str().is_some_and(|r| roles.contains(&r)))
                    .map(|m| text_of(&m["content"]))
            };
            let Some(user) = first(&["user"]) else {
                return Uuid::new_v4().to_string();
            };
            // Anthropic puts the system prompt at the top level, OpenAI in
            // the messages.
            h.update(text_of(&body["system"]).as_bytes());
            h.update(first(&["system", "developer"]).unwrap_or_default().as_bytes());
            h.update(b"|");
            h.update(user.as_bytes());
        }
    }
    let hex: String = h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("1router-{hex}")
}

/// Text only: block metadata such as `cache_control` moves between turns.
/// Non-text blocks are kept whole so image-only openers still differ.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| b["text"].as_str().map_or_else(|| b.to_string(), str::to_string))
            .collect(),
        _ => String::new(),
    }
}
