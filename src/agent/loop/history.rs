use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::ProviderHistoryConfig;
use crate::provider::{ChatMessage, ChatRole};

/// Prefix length: system prompt + initial user goal (not configurable).
pub(crate) const HISTORY_PREFIX_LEN: usize = 2;

/// Replaces executed `home.write` file bodies in chat history.
pub(crate) const WRITTEN_CONTENT_MARKER: &str = "[written; use home.read if needed]";

/// Soft cap for old `tool_result` payloads during budget compaction.
const OLD_TOOL_RESULT_MAX_CHARS: usize = 4_000;

pub(crate) fn push_message(
    messages: &mut Vec<ChatMessage>,
    full_history: &mut Vec<ChatMessage>,
    message: ChatMessage,
    history: &ProviderHistoryConfig,
    messages_prefix: usize,
) {
    full_history.push(message.clone());
    messages.push(message);
    // `full_history` never includes the pinned slot; keep the fixed prefix there.
    prune_message_history(full_history, history, HISTORY_PREFIX_LEN);
    prune_message_history(messages, history, messages_prefix);
}

/// Keeps `protected_prefix` leading messages (system, goal, and any pinned slot),
/// compacting old turn bodies before dropping by message count / character budget.
pub(crate) fn prune_message_history(
    messages: &mut Vec<ChatMessage>,
    history: &ProviderHistoryConfig,
    protected_prefix: usize,
) {
    if history_char_len(messages) > history.max_chars {
        compact_old_message_bodies(messages, protected_prefix);
    }
    prune_by_message_count(messages, history, protected_prefix);
    prune_by_char_budget(messages, history, protected_prefix);
}

/// After a successful `home.write`, strip the file body from the last assistant
/// directive in both the model window and the persisted transcript.
pub(crate) fn compact_executed_writes(
    messages: &mut [ChatMessage],
    full_history: &mut [ChatMessage],
    path: &str,
) {
    let path = normalize_history_path(path);
    compact_write_in_last_assistant(messages, &path);
    compact_write_in_last_assistant(full_history, &path);
}

fn compact_write_in_last_assistant(messages: &mut [ChatMessage], path: &str) {
    let Some(message) = messages
        .iter_mut()
        .rev()
        .find(|message| message.role == ChatRole::Assistant)
    else {
        return;
    };
    if let Some(compacted) = strip_write_content(message.content.as_ref(), path) {
        message.content = compacted.into();
    }
}

fn strip_write_content(content: &str, path: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(content).ok()?;
    let calls = value.get_mut("tool_calls")?.as_array_mut()?;
    let mut changed = false;
    for call in calls {
        let Some(object) = call.as_object_mut() else {
            continue;
        };
        if object.get("server").and_then(Value::as_str) != Some("home") {
            continue;
        }
        if object.get("tool").and_then(Value::as_str) != Some("write") {
            continue;
        }
        let Some(arguments) = object.get_mut("arguments").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(call_path) = arguments.get("path").and_then(Value::as_str) else {
            continue;
        };
        if normalize_history_path(call_path) != path {
            continue;
        }
        let had_body = arguments.remove("body").is_some();
        let previous = arguments.insert(
            "content".to_string(),
            Value::String(WRITTEN_CONTENT_MARKER.to_string()),
        );
        let replaced_content = match previous {
            Some(Value::String(text)) => text != WRITTEN_CONTENT_MARKER,
            Some(_) => true,
            None => true,
        };
        if had_body || replaced_content {
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    Some(value.to_string())
}

/// Lightens old turns while over budget: drop thoughts, shrink tool results,
/// and strip any remaining write bodies (except the latest assistant thought).
fn compact_old_message_bodies(messages: &mut [ChatMessage], protected_prefix: usize) {
    if messages.len() <= protected_prefix {
        return;
    }
    let last_assistant = messages
        .iter()
        .rposition(|message| message.role == ChatRole::Assistant);
    let last_idx = messages.len().saturating_sub(1);

    for (idx, message) in messages.iter_mut().enumerate().skip(protected_prefix) {
        match message.role {
            ChatRole::Assistant => {
                let keep_thought = Some(idx) == last_assistant;
                if let Some(compacted) =
                    compact_assistant_for_budget(message.content.as_ref(), keep_thought)
                {
                    message.content = compacted.into();
                }
            }
            ChatRole::User if idx != last_idx => {
                if let Some(compacted) = shrink_tool_result(message.content.as_ref()) {
                    message.content = compacted.into();
                }
            }
            _ => {}
        }
    }
}

fn compact_assistant_for_budget(content: &str, keep_thought: bool) -> Option<String> {
    let mut value: Value = serde_json::from_str(content).ok()?;
    let object = value.as_object_mut()?;
    let mut changed = false;
    if !keep_thought && object.remove("thought").is_some() {
        changed = true;
    }
    if let Some(calls) = object.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for call in calls {
            let Some(call_object) = call.as_object_mut() else {
                continue;
            };
            if call_object.get("server").and_then(Value::as_str) != Some("home") {
                continue;
            }
            if call_object.get("tool").and_then(Value::as_str) != Some("write") {
                continue;
            }
            let Some(arguments) = call_object
                .get_mut("arguments")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            let had_body = arguments.remove("body").is_some();
            let needs_marker = match arguments.get("content").and_then(Value::as_str) {
                Some(text) if text == WRITTEN_CONTENT_MARKER => false,
                Some(_) => true,
                None => had_body,
            };
            if needs_marker {
                arguments.insert(
                    "content".to_string(),
                    Value::String(WRITTEN_CONTENT_MARKER.to_string()),
                );
                changed = true;
            } else if had_body {
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    Some(value.to_string())
}

fn shrink_tool_result(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let tool_result = value.get("tool_result")?;
    let server = tool_result
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool = tool_result
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("");

    if tool_result.get("error").is_some() {
        return None;
    }

    if server == "home" && tool == "write" {
        let path = tool_result
            .pointer("/result/path")
            .and_then(Value::as_str)
            .or_else(|| tool_result.get("path").and_then(Value::as_str))
            .unwrap_or("");
        let compacted = json!({
            "tool_result": {
                "server": server,
                "tool": tool,
                "result": { "ok": true, "path": path }
            }
        });
        let text = compacted.to_string();
        if text.chars().count() < content.chars().count() {
            return Some(text);
        }
        return None;
    }

    if content.chars().count() <= OLD_TOOL_RESULT_MAX_CHARS {
        return None;
    }

    if server == "home" && (tool == "read" || tool == "list") {
        let result = tool_result.get("result").cloned().unwrap_or(Value::Null);
        let path = result
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let truncated = result
            .get("truncated")
            .cloned()
            .unwrap_or(Value::Bool(true));
        let offset = result.get("offset").cloned().unwrap_or(Value::Null);
        let next_offset = result.get("next_offset").cloned().unwrap_or(Value::Null);
        let body = result
            .get("content")
            .or_else(|| result.get("entries"))
            .map(std::string::ToString::to_string)
            .unwrap_or_default();
        let short = truncate_for_budget(&body, OLD_TOOL_RESULT_MAX_CHARS.saturating_div(2));
        let compacted = json!({
            "tool_result": {
                "server": server,
                "tool": tool,
                "result": {
                    "path": path,
                    "offset": offset,
                    "next_offset": next_offset,
                    "truncated": truncated,
                    "content": short,
                }
            }
        });
        return Some(compacted.to_string());
    }

    Some(truncate_for_budget(content, OLD_TOOL_RESULT_MAX_CHARS))
}

fn normalize_history_path(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    if normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

fn prune_by_message_count(
    messages: &mut Vec<ChatMessage>,
    history: &ProviderHistoryConfig,
    protected_prefix: usize,
) {
    let max_tail = history.max_tail_messages;
    let max_total = protected_prefix.saturating_add(max_tail);
    if messages.len() <= max_total {
        return;
    }
    // Drop to half the cap so the next turns only append. Cutting to the cap
    // itself would change the prefix on every subsequent message and bust the
    // provider prompt cache.
    let low_tail = (max_tail / 2).max(1);
    let tail_start = messages.len().saturating_sub(low_tail);
    if tail_start <= protected_prefix {
        return;
    }
    messages.drain(protected_prefix..tail_start);
}

fn prune_by_char_budget(
    messages: &mut Vec<ChatMessage>,
    history: &ProviderHistoryConfig,
    protected_prefix: usize,
) {
    if history_char_len(messages) <= history.max_chars {
        return;
    }
    // Same hysteresis as the message cap: once over the ceiling, fall to half
    // so later turns append instead of rewriting the cached prefix.
    let target = history.max_chars / 2;
    prune_down_to_chars(messages, protected_prefix, target, history.max_chars);
}

/// Drops oldest turns until the window is at or under `target_chars`.
/// A single remaining tail that is itself over `hard_cap` is truncated.
fn prune_down_to_chars(
    messages: &mut Vec<ChatMessage>,
    protected_prefix: usize,
    target_chars: usize,
    hard_cap: usize,
) {
    if history_char_len(messages) > target_chars {
        compact_old_message_bodies(messages, protected_prefix);
    }
    while messages.len() > protected_prefix && history_char_len(messages) > target_chars {
        if messages.len() == protected_prefix + 1 {
            let prefix_chars = history_char_len(&messages[..protected_prefix]);
            let budget_for_tail = target_chars.saturating_sub(prefix_chars).min(hard_cap);
            if budget_for_tail == 0 {
                messages.remove(protected_prefix);
                continue;
            }
            let tail = messages[protected_prefix].content.as_ref();
            let truncated_tail = truncate_for_budget(tail, budget_for_tail);
            if truncated_tail.chars().count() < tail.chars().count() {
                messages[protected_prefix].content = truncated_tail.into();
            }
            return;
        }
        drop_oldest_turn(messages, protected_prefix);
    }
}

/// Removes the oldest non-prefix turn. An assistant reply and the following
/// tool result leave together so a cut never splits a pair.
fn drop_oldest_turn(messages: &mut Vec<ChatMessage>, protected_prefix: usize) {
    if messages.len() <= protected_prefix {
        return;
    }
    let drop = if messages.len() > protected_prefix + 1
        && messages[protected_prefix].role == ChatRole::Assistant
        && messages[protected_prefix + 1].role == ChatRole::User
    {
        2
    } else {
        1
    };
    messages.drain(protected_prefix..protected_prefix + drop);
}

/// Fraction of the advertised window used as a ceiling when the operator did
/// not set a high-water mark. Not tied to a model name.
const DEFAULT_HIGH_WATER_NUMERATOR: u64 = 1;
const DEFAULT_HIGH_WATER_DENOMINATOR: u64 = 2;
/// Never plan a request past this share of the advertised window.
const WINDOW_CAP_NUMERATOR: u64 = 4;
const WINDOW_CAP_DENOMINATOR: u64 = 5;
/// Share of the window held back for the model's reply when no tighter cap applies.
const RESPONSE_RESERVE_DIVISOR: u64 = 16;
const RESPONSE_RESERVE_FLOOR: u64 = 4_096;

/// High-water mark in tokens, capped by [`WINDOW_CAP_NUMERATOR`]/[`WINDOW_CAP_DENOMINATOR`]
/// of `context_window_tokens`. `None` when neither a mark nor a window is configured.
fn effective_high_water(history: &ProviderHistoryConfig) -> Option<u64> {
    let cap = history
        .context_window_tokens
        .map(|window| (window * WINDOW_CAP_NUMERATOR / WINDOW_CAP_DENOMINATOR).max(1));
    let configured = history.high_water_tokens.or_else(|| {
        history.context_window_tokens.map(|window| {
            (window * DEFAULT_HIGH_WATER_NUMERATOR / DEFAULT_HIGH_WATER_DENOMINATOR).max(1)
        })
    });
    match (configured, cap) {
        (Some(high), Some(cap)) => Some(high.min(cap)),
        (Some(high), None) => Some(high),
        (None, _) => None,
    }
}

fn response_reserve_tokens(history: &ProviderHistoryConfig) -> u64 {
    match history.context_window_tokens {
        Some(window) => (window / RESPONSE_RESERVE_DIVISOR).max(RESPONSE_RESERVE_FLOOR),
        None => RESPONSE_RESERVE_FLOOR,
    }
}

struct TokenBudget {
    high: u64,
    low: u64,
    reserve: u64,
}

/// Resolved token budget. Low water stays far enough under high water that a
/// prune is not immediately over budget again.
fn token_budget(history: &ProviderHistoryConfig) -> Option<TokenBudget> {
    let high = effective_high_water(history)?;
    let reserve = response_reserve_tokens(history).min(high / 4).max(1);
    let mut low = history
        .low_water_tokens
        .unwrap_or(high / 2)
        .max(1)
        .min(high.saturating_sub(1));
    let room = high.saturating_sub(reserve).saturating_sub(1).max(1);
    if low > room {
        low = room;
    }
    Some(TokenBudget { high, low, reserve })
}

/// Size of the last provider request, used to estimate the next one from the
/// model's own tokenizer rather than a fixed character ratio.
#[derive(Debug, Clone, Default)]
pub(crate) struct PromptObservation {
    prompt_tokens: u64,
    prompt_chars: usize,
    message_count: usize,
    /// Fingerprint of the measured messages. Appends keep it; edits and drops do not.
    fingerprint: u64,
}

impl PromptObservation {
    pub(crate) fn observe(&mut self, messages: &[ChatMessage], prompt_tokens: u64) {
        if messages.is_empty() || prompt_tokens == 0 {
            return;
        }
        self.prompt_tokens = prompt_tokens;
        self.prompt_chars = history_char_len(messages);
        self.message_count = messages.len();
        self.fingerprint = fingerprint(messages);
    }

    fn chars_per_token(&self) -> Option<f64> {
        if self.prompt_tokens == 0 || self.prompt_chars == 0 {
            return None;
        }
        Some(self.prompt_chars as f64 / self.prompt_tokens as f64)
    }

    fn prefix_intact(&self, messages: &[ChatMessage]) -> bool {
        self.message_count > 0
            && messages.len() >= self.message_count
            && fingerprint(&messages[..self.message_count]) == self.fingerprint
    }

    /// Estimated prompt tokens of `messages`. `None` until a provider response
    /// has reported `prompt_tokens`.
    pub(crate) fn estimate(&self, messages: &[ChatMessage]) -> Option<u64> {
        let chars_per_token = self.chars_per_token()?;
        let current = history_char_len(messages);
        if self.prefix_intact(messages) {
            let extra = current.saturating_sub(self.prompt_chars);
            let added = (extra as f64 / chars_per_token).ceil() as u64;
            Some(self.prompt_tokens.saturating_add(added))
        } else {
            Some((current as f64 / chars_per_token).ceil() as u64)
        }
    }
}

fn fingerprint(messages: &[ChatMessage]) -> u64 {
    let mut hash: u64 = messages.len() as u64;
    for message in messages {
        hash = hash
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(Arc::as_ptr(&message.content) as *const () as usize as u64);
    }
    hash
}

/// Prunes when the estimated next request plus the reply reserve exceeds the
/// high-water mark, cutting whole turns down to the low-water mark.
/// Returns whether a prune ran. No-op until the provider has reported usage.
pub(crate) fn maybe_prune_for_context(
    messages: &mut Vec<ChatMessage>,
    history: &ProviderHistoryConfig,
    protected_prefix: usize,
    observation: &PromptObservation,
) -> bool {
    let Some(budget) = token_budget(history) else {
        return false;
    };
    let Some(estimate) = observation.estimate(messages) else {
        return false;
    };
    if estimate.saturating_add(budget.reserve) <= budget.high {
        return false;
    }
    let Some(chars_per_token) = observation.chars_per_token() else {
        return false;
    };
    let target_chars = (budget.low as f64 * chars_per_token).ceil() as usize;
    let before_chars = history_char_len(messages);
    prune_down_to_chars(messages, protected_prefix, target_chars, history.max_chars);
    history_char_len(messages) < before_chars
}

/// One-shot cut after the provider rejects the request for context length.
/// Uses the token low-water mark when a measurement exists, otherwise drops
/// half of the unprotected tail.
pub(crate) fn emergency_prune_context(
    messages: &mut Vec<ChatMessage>,
    history: &ProviderHistoryConfig,
    protected_prefix: usize,
    observation: &PromptObservation,
) {
    if let (Some(budget), Some(chars_per_token)) =
        (token_budget(history), observation.chars_per_token())
    {
        let target_chars = (budget.low as f64 * chars_per_token).ceil() as usize;
        prune_down_to_chars(messages, protected_prefix, target_chars, history.max_chars);
        return;
    }
    let tail = messages.len().saturating_sub(protected_prefix);
    if tail == 0 {
        return;
    }
    let drop = (tail / 2).max(1).min(tail);
    let end = protected_prefix + drop;
    messages.drain(protected_prefix..end);
}

/// Provider body that rejects the request because it does not fit the window.
pub(crate) fn is_context_overflow_body(status: u16, body: &str) -> bool {
    if status != 400 && status != 413 {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("context length")
        || lower.contains("context_length")
        || lower.contains("maximum context")
        || lower.contains("context window")
        || lower.contains("too many tokens")
}

fn truncate_for_budget(content: &str, max_chars: usize) -> String {
    const MARKER: &str = "\n...[truncated for history budget]";
    let char_count = content.chars().count();
    if char_count <= max_chars {
        return content.to_string();
    }

    let marker_chars = MARKER.chars().count();
    if max_chars <= marker_chars {
        return content.chars().take(max_chars).collect();
    }

    let head_chars = max_chars - marker_chars;
    let mut out = String::with_capacity(max_chars.saturating_add(8));
    out.extend(content.chars().take(head_chars));
    out.push_str(MARKER);
    out
}

pub(crate) fn history_char_len(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|message| message.content.chars().count())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_history() -> ProviderHistoryConfig {
        ProviderHistoryConfig::default()
    }

    #[test]
    fn push_message_prunes_full_history_to_same_budget_as_messages() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        let mut full_history = messages.clone();

        for i in 0..40 {
            push_message(
                &mut messages,
                &mut full_history,
                ChatMessage::new(ChatRole::Assistant, format!("assistant-{i}")),
                &history,
                HISTORY_PREFIX_LEN,
            );
            push_message(
                &mut messages,
                &mut full_history,
                ChatMessage::new(ChatRole::User, format!("user-{i}")),
                &history,
                HISTORY_PREFIX_LEN,
            );
        }

        assert_eq!(full_history.len(), messages.len());
        assert!(full_history.len() <= HISTORY_PREFIX_LEN + history.max_tail_messages);
        assert_eq!(full_history[0].content.as_ref(), "system");
        assert_eq!(full_history[1].content.as_ref(), "goal");
        assert_eq!(full_history.last().unwrap().content.as_ref(), "user-39");
    }

    #[test]
    fn full_history_respects_char_budget() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        let mut full_history = messages.clone();

        push_message(
            &mut messages,
            &mut full_history,
            ChatMessage::new(ChatRole::Assistant, "a".repeat(80_000)),
            &history,
            HISTORY_PREFIX_LEN,
        );
        push_message(
            &mut messages,
            &mut full_history,
            ChatMessage::new(ChatRole::User, "b".repeat(80_000)),
            &history,
            HISTORY_PREFIX_LEN,
        );
        push_message(
            &mut messages,
            &mut full_history,
            ChatMessage::new(ChatRole::Assistant, "c".repeat(80_000)),
            &history,
            HISTORY_PREFIX_LEN,
        );

        assert!(history_char_len(&full_history) <= history.max_chars);
        assert_eq!(full_history[0].content.as_ref(), "system");
        assert_eq!(full_history[1].content.as_ref(), "goal");
        assert_eq!(
            full_history.last().unwrap().content.as_ref(),
            &"c".repeat(80_000)
        );
    }

    #[test]
    fn prune_message_history_keeps_prefix_and_tail() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..40 {
            messages.push(ChatMessage::new(
                ChatRole::Assistant,
                format!("assistant-{i}"),
            ));
            messages.push(ChatMessage::new(ChatRole::User, format!("user-{i}")));
        }

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert_eq!(messages[0].content.as_ref(), "system");
        assert_eq!(messages[1].content.as_ref(), "goal");
        assert!(messages.len() <= HISTORY_PREFIX_LEN + history.max_tail_messages);
        assert_eq!(messages.last().unwrap().content.as_ref(), "user-39");
    }

    #[test]
    fn prune_message_history_enforces_char_budget() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        messages.push(ChatMessage::new(ChatRole::Assistant, "a".repeat(80_000)));
        messages.push(ChatMessage::new(ChatRole::User, "b".repeat(80_000)));
        messages.push(ChatMessage::new(ChatRole::Assistant, "c".repeat(80_000)));

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert_eq!(messages[0].content.as_ref(), "system");
        assert_eq!(messages[1].content.as_ref(), "goal");
        assert!(history_char_len(&messages) <= history.max_chars);
        assert_eq!(messages.last().unwrap().content.chars().count(), 80_000);
        assert_eq!(
            messages.last().unwrap().content.as_ref(),
            &"c".repeat(80_000)
        );
        // Oldest oversized middle turn is dropped first.
        assert!(!messages
            .iter()
            .any(|message| message.content.as_ref() == "a".repeat(80_000)));
    }

    #[test]
    fn prune_message_history_handles_single_oversized_tool_result() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::new(ChatRole::User, "t".repeat(100_000)),
            ChatMessage::new(ChatRole::Assistant, "ok"),
        ];

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert!(history_char_len(&messages) <= history.max_chars);
        assert_eq!(messages[0].content.as_ref(), "system");
        assert_eq!(messages[1].content.as_ref(), "goal");
        // 100k fits under the 200k budget with prefix retained.
        assert!(messages
            .iter()
            .any(|message| message.content.chars().count() == 100_000));
    }

    #[test]
    fn prune_message_history_truncates_single_tail_when_over_budget() {
        let history = test_history();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::new(ChatRole::User, "t".repeat(300_000)),
        ];

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert_eq!(messages.len(), HISTORY_PREFIX_LEN + 1);
        assert!(history_char_len(&messages) <= history.max_chars);
        assert!(messages[HISTORY_PREFIX_LEN]
            .content
            .contains("...[truncated for history budget]"));
    }

    #[test]
    fn prune_keeps_attachment_metadata_when_text_is_truncated() {
        let history = test_history();
        let attachment = crate::provider::Attachment {
            id: "att-0123456789abcdef0123456789abcdef".to_string(),
            name: "shot.png".to_string(),
            media_type: "image/png".to_string(),
            size_bytes: 8,
            kind: crate::provider::AttachmentKind::Image,
            storage_ref: "attachments/att-0123456789abcdef0123456789abcdef/blob".to_string(),
            sha256: "abcd".to_string(),
        };
        let mut messages = vec![
            ChatMessage::with_attachments(ChatRole::System, "system", vec![attachment.clone()])
                .expect("prefix"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::with_attachments(ChatRole::User, "t".repeat(300_000), vec![attachment])
                .expect("tail"),
        ];

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert_eq!(messages[0].attachments.len(), 1);
        assert_eq!(
            messages[0].attachments[0].storage_ref,
            "attachments/att-0123456789abcdef0123456789abcdef/blob"
        );
        assert_eq!(messages[HISTORY_PREFIX_LEN].attachments.len(), 1);
        assert!(messages[HISTORY_PREFIX_LEN]
            .content
            .contains("...[truncated for history budget]"));
    }

    #[test]
    fn prune_drops_a_whole_message_with_its_attachments() {
        let history = ProviderHistoryConfig {
            max_tail_messages: 1,
            max_chars: 200_000,
            ..ProviderHistoryConfig::default()
        };
        let attachment = crate::provider::Attachment {
            id: "att-0123456789abcdef0123456789abcdef".to_string(),
            name: "notes.txt".to_string(),
            media_type: "text/plain".to_string(),
            size_bytes: 3,
            kind: crate::provider::AttachmentKind::Text,
            storage_ref: "attachments/att-0123456789abcdef0123456789abcdef/blob".to_string(),
            sha256: "abcd".to_string(),
        };
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::with_attachments(ChatRole::User, "drop-me", vec![attachment])
                .expect("middle"),
            ChatMessage::new(ChatRole::Assistant, "keep"),
        ];

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert!(messages
            .iter()
            .all(|message| message.attachments.is_empty()));
        assert_eq!(messages.last().expect("tail").content.as_ref(), "keep");
    }

    #[test]
    fn prune_message_history_respects_larger_configured_window() {
        let history = ProviderHistoryConfig {
            max_tail_messages: 80,
            max_chars: 500_000,
            ..ProviderHistoryConfig::default()
        };
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..40 {
            messages.push(ChatMessage::new(
                ChatRole::Assistant,
                format!("assistant-{i}"),
            ));
            messages.push(ChatMessage::new(ChatRole::User, format!("user-{i}")));
        }

        let before_len = messages.len();
        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert_eq!(messages.len(), before_len);
        assert!(messages
            .iter()
            .any(|message| message.content.as_ref() == "assistant-0"));
        assert_eq!(messages.last().unwrap().content.as_ref(), "user-39");
    }

    #[test]
    fn compact_executed_writes_strips_matching_content() {
        let body = "x".repeat(5_000);
        let assistant = json!({
            "done": false,
            "thought": "write file",
            "tool_calls": [{
                "server": "home",
                "tool": "write",
                "arguments": {"path": "out/a.md", "content": body}
            }],
            "result": null
        })
        .to_string();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::new(ChatRole::Assistant, assistant.clone()),
        ];
        let mut full_history = messages.clone();

        compact_executed_writes(&mut messages, &mut full_history, "out/a.md");

        for history in [&messages, &full_history] {
            let content = history[2].content.as_ref();
            assert!(content.contains(WRITTEN_CONTENT_MARKER));
            assert!(!content.contains(&body));
            assert!(content.contains("write file"));
            let parsed: Value = serde_json::from_str(content).expect("json");
            assert_eq!(parsed["thought"], "write file");
            assert_eq!(parsed["tool_calls"][0]["arguments"]["path"], "out/a.md");
        }
    }

    #[test]
    fn compact_old_bodies_strips_thought_and_shrinks_tool_results_when_over_budget() {
        let history = ProviderHistoryConfig {
            max_tail_messages: 30,
            max_chars: 8_000,
            ..ProviderHistoryConfig::default()
        };
        let big_read = json!({
            "tool_result": {
                "server": "home",
                "tool": "read",
                "result": {
                    "path": "in/big.txt",
                    "offset": 0,
                    "truncated": false,
                    "next_offset": null,
                    "content": "r".repeat(20_000)
                }
            }
        })
        .to_string();
        let old_assistant = json!({
            "done": false,
            "thought": "long thought about reading",
            "tool_calls": [{
                "server": "home",
                "tool": "read",
                "arguments": {"path": "in/big.txt"}
            }],
            "result": null
        })
        .to_string();
        let latest = json!({
            "done": false,
            "thought": "keep me",
            "tool_calls": [],
            "result": null
        })
        .to_string();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
            ChatMessage::new(ChatRole::Assistant, old_assistant),
            ChatMessage::new(ChatRole::User, big_read),
            ChatMessage::new(ChatRole::Assistant, latest),
        ];

        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);

        assert!(history_char_len(&messages) <= history.max_chars);
        let old = messages
            .iter()
            .find(|message| {
                message.role == ChatRole::Assistant && message.content.contains("in/big.txt")
            })
            .expect("old assistant retained or compacted");
        let old_json: Value = serde_json::from_str(old.content.as_ref()).expect("old json");
        assert!(old_json.get("thought").is_none());
        let latest = messages.last().expect("latest");
        let latest_json: Value =
            serde_json::from_str(latest.content.as_ref()).expect("latest json");
        assert_eq!(latest_json["thought"], "keep me");
    }

    #[test]
    fn message_cap_prune_then_appends_without_touching_the_kept_prefix() {
        let history = ProviderHistoryConfig {
            max_tail_messages: 4,
            ..ProviderHistoryConfig::default()
        };
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..4 {
            messages.push(ChatMessage::new(ChatRole::Assistant, format!("a-{i}")));
            messages.push(ChatMessage::new(ChatRole::User, format!("u-{i}")));
        }
        // One past the cap: cut to half (2 tail messages), not to the cap.
        messages.push(ChatMessage::new(ChatRole::Assistant, "overflow"));
        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);
        assert_eq!(messages.len(), HISTORY_PREFIX_LEN + 2);
        let kept = messages[HISTORY_PREFIX_LEN].content.clone();
        let kept_again = messages[HISTORY_PREFIX_LEN + 1].content.clone();

        // Grow back up to the cap. The kept tail must stay byte-identical.
        messages.push(ChatMessage::new(ChatRole::User, "more-1"));
        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);
        messages.push(ChatMessage::new(ChatRole::Assistant, "more-2"));
        prune_message_history(&mut messages, &history, HISTORY_PREFIX_LEN);
        assert_eq!(messages[HISTORY_PREFIX_LEN].content, kept);
        assert_eq!(messages[HISTORY_PREFIX_LEN + 1].content, kept_again);
        assert_eq!(messages.last().unwrap().content.as_ref(), "more-2");
    }

    #[test]
    fn token_prune_uses_reported_prompt_tokens_and_then_only_appends() {
        let history = ProviderHistoryConfig {
            max_tail_messages: 80,
            max_chars: 500_000,
            high_water_tokens: Some(1_000),
            low_water_tokens: Some(400),
            ..ProviderHistoryConfig::default()
        };
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..6 {
            messages.push(ChatMessage::new(
                ChatRole::Assistant,
                format!("turn-{i}-{}", "x".repeat(100)),
            ));
            messages.push(ChatMessage::new(ChatRole::User, format!("result-{i}")));
        }
        let mut observation = PromptObservation::default();
        // No usage yet: the character budget is the only limiter, and it is not hit.
        assert!(!maybe_prune_for_context(
            &mut messages,
            &history,
            HISTORY_PREFIX_LEN,
            &observation
        ));
        let before = messages.len();
        observation.observe(&messages, 900);
        // 200 new characters at the observed ratio (~chars/900) plus the reply
        // reserve crosses the high-water mark.
        messages.push(ChatMessage::new(ChatRole::Assistant, "y".repeat(2_000)));
        assert!(maybe_prune_for_context(
            &mut messages,
            &history,
            HISTORY_PREFIX_LEN,
            &observation
        ));
        assert!(messages.len() < before);
        assert_eq!(messages[0].content.as_ref(), "system");
        assert_eq!(messages[1].content.as_ref(), "goal");
        assert!(messages.last().unwrap().content.starts_with("y"));
        // Oldest turn is gone; the cut removed an assistant/user pair.
        assert!(!messages
            .iter()
            .any(|message| message.content.starts_with("turn-0-")));

        let stable = messages[HISTORY_PREFIX_LEN].content.clone();
        messages.push(ChatMessage::new(ChatRole::User, "small"));
        assert!(!maybe_prune_for_context(
            &mut messages,
            &history,
            HISTORY_PREFIX_LEN,
            &observation
        ));
        assert_eq!(messages[HISTORY_PREFIX_LEN].content, stable);
    }

    #[test]
    fn context_window_caps_the_configured_high_water() {
        let history = ProviderHistoryConfig {
            context_window_tokens: Some(1_000),
            high_water_tokens: Some(50_000),
            low_water_tokens: Some(100),
            ..ProviderHistoryConfig::default()
        };
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "s"),
            ChatMessage::new(ChatRole::User, "g"),
            ChatMessage::new(ChatRole::Assistant, "x".repeat(4_000)),
        ];
        let mut observation = PromptObservation::default();
        observation.observe(&messages, 900);
        messages.push(ChatMessage::new(ChatRole::User, "y".repeat(4_000)));
        assert!(maybe_prune_for_context(
            &mut messages,
            &history,
            HISTORY_PREFIX_LEN,
            &observation
        ));
        assert!(messages.len() < 5);
    }

    #[test]
    fn emergency_prune_drops_half_the_tail_without_a_measurement() {
        let history = ProviderHistoryConfig::default();
        let mut messages = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..4 {
            messages.push(ChatMessage::new(ChatRole::User, format!("m-{i}")));
        }
        emergency_prune_context(
            &mut messages,
            &history,
            HISTORY_PREFIX_LEN,
            &PromptObservation::default(),
        );
        assert_eq!(messages.len(), HISTORY_PREFIX_LEN + 2);
        assert_eq!(messages[0].content.as_ref(), "system");
        assert_eq!(messages.last().unwrap().content.as_ref(), "m-3");
    }

    #[test]
    fn context_overflow_body_matches_provider_wording() {
        assert!(is_context_overflow_body(
            400,
            "This model's maximum context length is 8192 tokens"
        ));
        assert!(is_context_overflow_body(
            400,
            "{\"error\":{\"code\":\"context_length_exceeded\"}}"
        ));
        assert!(!is_context_overflow_body(400, "invalid api key"));
        assert!(!is_context_overflow_body(500, "maximum context length"));
    }
}
