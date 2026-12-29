//! Provider traits and shared chat types.
//!
//! Stable: [`ModelClient`], [`ChatMessage`], [`ModelResponse`], [`Error`].
//! The OpenAI-compatible HTTP adapter is `pub(crate)`.

pub(crate) mod openai_compat;
#[cfg(test)]
pub(crate) mod raw_http_test_server;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::billing::{BillableMetric, ProviderAttemptAccounting};
use crate::limits::TokenUsage;

/// Provider-layer error returned by [`ModelClient`] implementations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("missing provider API key in environment variable `{0}`")]
    MissingApiKey(String),
    #[error("invalid provider base_url: {0}")]
    InvalidBaseUrl(String),
    #[error("http transport error: {}", transport_error_detail(.0))]
    Http(#[from] reqwest::Error),
    #[error("request timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u64 },
    #[error("provider returned status {status}: {body}")]
    HttpStatus { status: StatusCode, body: String },
    #[error("failed to decode provider response: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("provider response has no choices")]
    EmptyChoices,
    /// The request was rejected before it was sent because attachments cannot be shown to the model.
    #[error("{message}")]
    Attachments { message: String },
}

impl Error {
    /// Classifies a transport failure: a timeout (while connecting, waiting for headers, or
    /// reading the body) becomes [`Error::Timeout`]; everything else stays [`Error::Http`].
    pub(crate) fn from_transport(err: reqwest::Error, timeout_ms: u64) -> Self {
        if err.is_timeout() {
            Self::Timeout { timeout_ms }
        } else {
            Self::Http(err)
        }
    }
}

/// Wrapper texts that reqwest/hyper emit without naming the underlying cause.
const GENERIC_TRANSPORT_WRAPPERS: [&str; 4] = [
    "error decoding response body",
    "request or response body error",
    "error sending request",
    "error reading a body from connection",
];

/// Describes a transport error by its underlying cause.
///
/// reqwest reports body read failures (timeouts, truncated or reset connections) as
/// `error decoding response body`, and send failures as `error sending request`, which hides
/// the actual reason. This walks the `source` chain, skipping those empty wrappers. When the
/// chain has nothing more specific, the original text is returned.
pub(crate) fn transport_error_detail(err: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut source = std::error::Error::source(err);
    while let Some(link) = source {
        let text = link.to_string();
        let generic = GENERIC_TRANSPORT_WRAPPERS
            .iter()
            .any(|wrapper| text.starts_with(wrapper));
        if !generic && parts.last() != Some(&text) {
            parts.push(text);
        }
        source = link.source();
    }
    if parts.is_empty() {
        err.to_string()
    } else {
        parts.join(": ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

pub use kbshff_attachments::{Attachment, AttachmentKind};

/// A message that has neither text nor attachments.
#[derive(Debug, Error)]
#[error("chat message needs text or at least one attachment")]
pub struct EmptyChatMessage;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: Arc<str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

impl ChatMessage {
    #[must_use]
    pub fn new(role: ChatRole, content: impl Into<Arc<str>>) -> Self {
        Self {
            role,
            content: content.into(),
            attachments: Vec::new(),
        }
    }

    /// Builds a message that may contain only attachments.
    ///
    /// # Errors
    ///
    /// Returns [`EmptyChatMessage`] when both the text and the attachment list are empty.
    pub fn with_attachments(
        role: ChatRole,
        content: impl Into<Arc<str>>,
        attachments: Vec<Attachment>,
    ) -> Result<Self, EmptyChatMessage> {
        let content = content.into();
        if content.is_empty() && attachments.is_empty() {
            return Err(EmptyChatMessage);
        }
        Ok(Self {
            role,
            content,
            attachments,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: String,
    pub usage: TokenUsage,
}

/// A completion plus accounting for every physical provider attempt.
#[derive(Debug)]
pub struct AccountedModelResponse {
    pub response: ModelResponse,
    pub attempts: Vec<ProviderAttemptAccounting>,
}

/// Provider failure that retains any retry-attempt accounting already observed.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct AccountedProviderError {
    #[source]
    pub error: Error,
    pub attempts: Vec<ProviderAttemptAccounting>,
}

/// Object-safe model client; `async_trait` is required because native `async fn` in traits is not
/// dyn-compatible for `Arc<dyn ModelClient>`.
#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn complete(&self, messages: &[ChatMessage]) -> Result<ModelResponse, Error>;

    /// Completes with per-attempt accounting. Existing clients receive a
    /// conservative compatibility record from their basic [`ModelResponse`].
    async fn complete_accounted(
        &self,
        messages: &[ChatMessage],
    ) -> Result<AccountedModelResponse, AccountedProviderError> {
        match self.complete(messages).await {
            Ok(response) => {
                let usage = response.usage;
                let mut billable_metrics = std::collections::BTreeMap::new();
                billable_metrics.insert(BillableMetric::InputTokens, usage.prompt_tokens);
                billable_metrics.insert(BillableMetric::OutputTokens, usage.completion_tokens);
                let attempt = ProviderAttemptAccounting {
                    attempt: 1,
                    provider_id: "custom".to_string(),
                    requested_model: "unknown".to_string(),
                    resolved_model: None,
                    service_tier: None,
                    request_id: None,
                    http_status: None,
                    occurred_at_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |duration| duration.as_millis()),
                    usage_reported: usage.total_tokens > 0,
                    usage,
                    billable_metrics,
                    reported_cost: None,
                    error: None,
                    finish_reason: None,
                    native_tool_calls: None,
                };
                Ok(AccountedModelResponse {
                    response,
                    attempts: vec![attempt],
                })
            }
            Err(error) => Err(AccountedProviderError {
                error,
                attempts: Vec::new(),
            }),
        }
    }
}
