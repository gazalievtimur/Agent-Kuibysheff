use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;
use tracing::{info, instrument, warn};

use super::directive::{
    approx_json_object_count, content_preview, parse_directive, DirectiveFailureKind,
    ToolCallDirective,
};
use super::history::{
    placeholder_write_error, prune_message_history, push_message, PromptObservation,
    HISTORY_PREFIX_LEN,
};
use crate::access::QualifiedTool;
use crate::agent::{generate_run_id, AgentEvent, AgentEventTx, RunCancel};
use crate::billing::{BillingError, CostResolverChain, RunCostReport, RunCostTracker};
use crate::config::ProviderHistoryConfig;
use crate::event_mcp::{EventMcpError, EventStage, NoopPipelineEvents, PipelineEvents};
use crate::limits::{LimitExceeded, LimitsConfig, RunMetrics};
use crate::logging::{Loggers, LoggingError};
use crate::output::{RunOutput, StopReason, UsageReport};
use crate::prompt::AGENT_AS_MCP_BLOCK;
use crate::provider::{ChatMessage, ChatRole, ModelClient};
use crate::tool_api::ToolExecutor;

/// Turns without a tool call and without `done`, counted since the last tool call.
const IDLE_TURN_STOP_LIMIT: u32 = 5;
const IDLE_TURN_STOP: &str = "Execution stopped: the model kept replying without a tool call and without done, so the run made no progress.";
const IDLE_TURN_HINT: &str = "The previous reply had an empty tool_calls list and done=false, so nothing happened. Take the next step now: put at least one call into tool_calls, or set done to true with a result when the work is finished.";
/// Consecutive replies that declare `body: "raw"` and send no `<<<FILE` body.
const MISSING_RAW_BODY_STOP_LIMIT: u32 = 3;
const MISSING_RAW_BODY_STOP: &str = "Execution stopped: file was not written because the reply declared a raw home.write body and did not send file bytes.";
/// Cap for tool-result JSON shown to the model. Must stay above the default
/// `home.read` window (`DEFAULT_MAX_CHARS` = 50_000 in `tools::fs_home`) plus
/// JSON wrapper overhead, otherwise needles near the end of a default window
/// are silently dropped by head-only truncation.
const MODEL_TOOL_RESULT_MAX_CHARS: usize = 60_000;
const PINNED_MAX_CHARS: usize = 12_000;
const PINNED_HEADER: &str =
    "Pinned files (refreshed each turn; do not re-read a path listed here):";

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("provider failure: {0}")]
    Provider(#[from] crate::provider::Error),
    #[error("tool failure: {0}")]
    Tool(#[from] crate::tool_api::ToolError),
    #[error("failed to decode model directive: {0}")]
    DirectiveDecode(#[from] serde_json::Error),
    #[error("internal logging failure: {0}")]
    Logging(#[from] LoggingError),
    #[error("Event-MCP failure: {0}")]
    EventMcp(#[from] EventMcpError),
    #[error("billing failure: {0}")]
    Billing(#[from] BillingError),
    /// An attachment in the model window is missing or does not match its metadata.
    #[error("attachment failure: {0}")]
    Attachment(String),
}

#[derive(Clone)]
pub struct AgentRunRequest {
    pub prompt: String,
    pub system_prompt: String,
    pub input_files_context: String,
    pub limits: LimitsConfig,
    /// Model context-window pruning budgets (`provider.history`).
    pub history: ProviderHistoryConfig,
    /// Cooperative cancel + wall-clock deadline for this run.
    pub cancel: RunCancel,
    /// Optional progress sink (ACP streaming); no-op for CLI `run`.
    pub events: AgentEventTx,
    /// Agent home used to refresh [`Self::pinned_files`] each turn.
    pub home: PathBuf,
    /// Relative home paths kept in a history slot that pruning does not drop.
    pub pinned_files: Vec<String>,
    /// Saved transcript to resume; when set, replaces the fresh system+goal seed.
    pub resume_messages: Option<Vec<ChatMessage>>,
    /// Files already copied into the agent home for this turn.
    pub attachments: Vec<crate::provider::Attachment>,
    /// Prompt block describing [`Self::attachments`]. Does not contain file bytes.
    pub attachment_note: String,
}

pub struct AgentEngine {
    model: Arc<dyn ModelClient>,
    tools: Arc<dyn ToolExecutor>,
    pipeline_events: Arc<dyn PipelineEvents>,
    billing_resolver: Arc<CostResolverChain>,
    billing_currency: String,
    run_id: String,
    loggers: Loggers,
}

impl AgentEngine {
    pub fn new(
        model: Arc<dyn ModelClient>,
        tools: Arc<dyn ToolExecutor>,
        loggers: Loggers,
    ) -> Self {
        Self {
            model,
            tools,
            pipeline_events: Arc::new(NoopPipelineEvents),
            billing_resolver: Arc::new(CostResolverChain::default()),
            billing_currency: "USD".to_string(),
            run_id: generate_run_id(),
            loggers,
        }
    }

    /// Attaches an information-flow event pipeline to this engine.
    #[must_use]
    pub fn with_pipeline_events(mut self, pipeline_events: Arc<dyn PipelineEvents>) -> Self {
        self.pipeline_events = pipeline_events;
        self
    }

    /// Attaches the host-owned cost resolver and run identity.
    #[must_use]
    pub fn with_billing(
        mut self,
        resolver: Arc<CostResolverChain>,
        currency: impl Into<String>,
        run_id: impl Into<String>,
    ) -> Self {
        self.billing_resolver = resolver;
        self.billing_currency = currency.into();
        self.run_id = run_id.into();
        self
    }

    pub async fn run(&self, request: AgentRunRequest) -> RunOutput {
        let result = self.run_inner(request).await;
        self.loggers.shutdown().await;
        match result {
            Ok(out) => out,
            Err((err, usage)) => RunOutput {
                run_id: self.run_id.clone(),
                result: err.to_string(),
                usage,
                stop_reason: StopReason::Error,
                logs: self.loggers.report(),
            },
        }
    }

    #[instrument(skip(self, request), fields(prompt_len = request.prompt.len()))]
    #[allow(clippy::too_many_lines)]
    // AgentError + UsageReport exceeds the clippy large-Err threshold; kept inline for call-site clarity.
    #[allow(clippy::result_large_err)]
    async fn run_inner(
        &self,
        mut request: AgentRunRequest,
    ) -> Result<RunOutput, (AgentError, UsageReport)> {
        let available_tools = self.tools.available_tools();
        let mut messages = initial_messages(
            &request.prompt,
            std::mem::take(&mut request.system_prompt),
            &request.input_files_context,
            &available_tools,
            request.resume_messages.take(),
            std::mem::take(&mut request.attachments),
            &request.attachment_note,
        );
        let AgentRunRequest {
            limits,
            history,
            cancel,
            home,
            pinned_files,
            ..
        } = &request;
        let mut full_history = messages.clone();
        let model_prefix = HISTORY_PREFIX_LEN.saturating_add(usize::from(!pinned_files.is_empty()));
        // Resume / continue-from may load a fat transcript; compact before the first model call.
        prune_message_history(&mut messages, history, model_prefix);
        prune_message_history(&mut full_history, history, HISTORY_PREFIX_LEN);
        let metrics = RunMetrics::new();
        let cost_tracker =
            RunCostTracker::new(self.billing_currency.clone(), limits.max_cost.clone()).map_err(
                |error| {
                    (
                        error.into(),
                        build_usage_report(&metrics, RunCostReport::default()),
                    )
                },
            )?;
        let final_result = String::new();
        let stop_reason = StopReason::LimitReached;
        let diag = RunDiagnostics::default();
        let absent_paths: HashSet<String> = HashSet::new();
        let missing_raw_body_streak: u32 = 0;

        // Align hard deadline with RunMetrics wall clock (not composition-root setup time).
        cancel.arm_deadline(Duration::from_secs(limits.max_duration_sec));

        let mut state = RunState {
            messages,
            full_history,
            metrics,
            cost_tracker,
            final_result,
            stop_reason,
            diag,
            absent_paths,
            missing_raw_body_streak,
            idle_turns: 0,
            prompt_observation: PromptObservation::default(),
        };
        loop {
            if !pinned_files.is_empty() {
                let pinned = tokio::select! {
                    biased;
                    () = cancel.token().cancelled() => {
                        set_cancel_or_duration_stop(
                            cancel, &state.metrics, limits,
                            &mut state.final_result, &mut state.stop_reason,
                        );
                        break;
                    }
                    result = load_pinned_message(home, pinned_files, cancel) => {
                        result.unwrap_or_else(|error| {
                            warn!(kind = %error.kind(), "failed to refresh pinned context");
                            format!("{PINNED_HEADER}\n(unavailable: {})\n", error.kind())
                        })
                    }
                };
                upsert_pinned_message(&mut state.messages, &pinned);
            }
            if should_stop_for_duration(
                &state.metrics,
                limits,
                &mut state.final_result,
                &mut state.stop_reason,
            ) {
                break;
            }
            if should_stop_for_cancel(
                cancel,
                &state.metrics,
                limits,
                &mut state.final_result,
                &mut state.stop_reason,
            ) {
                break;
            }
            if state.cost_tracker.limit_hit() {
                state.final_result = "Execution stopped due to limit: max_cost".to_string();
                state.stop_reason = StopReason::LimitReached;
                break;
            }
            match state.metrics.pre_step_check(limits) {
                Ok(()) => {}
                Err(limit) => {
                    state.final_result =
                        format!("Execution stopped due to limit: {}", limit_name(limit));
                    state.stop_reason = StopReason::LimitReached;
                    break;
                }
            }
            state.metrics.begin_iteration();
            let iteration = state.metrics.iterations();

            let Some(completion) = self.request_model(&request, &mut state, iteration).await?
            else {
                break;
            };
            if state.metrics.tokens_limit_hit(limits) {
                state.final_result = "Execution stopped due to limit: max_tokens".to_string();
                state.stop_reason = StopReason::LimitReached;
                break;
            }
            if state.cost_tracker.limit_hit() {
                state.final_result = "Execution stopped due to limit: max_cost".to_string();
                state.stop_reason = StopReason::LimitReached;
                break;
            }
            if should_stop_for_duration(
                &state.metrics,
                limits,
                &mut state.final_result,
                &mut state.stop_reason,
            ) {
                break;
            }
            if should_stop_for_cancel(
                cancel,
                &state.metrics,
                limits,
                &mut state.final_result,
                &mut state.stop_reason,
            ) {
                break;
            }

            let directive = match self
                .process_response(&request, &mut state, iteration, &completion.content)
                .await
            {
                ResponseAction::Directive(directive) => directive,
                ResponseAction::Retry => continue,
                ResponseAction::Stop => break,
            };
            self.execute_tools(&request, &mut state, iteration, directive.tool_calls)
                .await;

            if state.stop_reason == StopReason::LimitReached && !state.final_result.is_empty() {
                break;
            }

            if directive.done {
                state.final_result = directive
                    .result
                    .unwrap_or("Agent marked done without explicit result".to_string());
                state.stop_reason = StopReason::GoalReached;
                if !state.diag.home_run_ok {
                    warn!(
                        iterations = iteration,
                        parse_failures = state.diag.parse_failures,
                        tools_executed = state.diag.tools_executed,
                        home_write_ok = state.diag.home_write_ok,
                        "goal_reached without successful home.run"
                    );
                }
                info!(iterations = iteration, "agent goal reached");
                break;
            }

            prune_message_history(&mut state.messages, history, model_prefix);
        }

        self.finish_run(&request, state).await
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct RunDiagnostics {
    parse_failures: u32,
    native_markup_recovered: u32,
    tools_executed: u32,
    home_write_ok: bool,
    home_run_ok: bool,
}

struct RunState {
    messages: Vec<ChatMessage>,
    full_history: Vec<ChatMessage>,
    metrics: RunMetrics,
    cost_tracker: RunCostTracker,
    final_result: String,
    stop_reason: StopReason,
    diag: RunDiagnostics,
    absent_paths: HashSet<String>,
    missing_raw_body_streak: u32,
    /// Idle turns since the last tool call. A rejected reply does not reset it.
    idle_turns: u32,
    /// Last provider-reported prompt size, for the next token estimate.
    prompt_observation: PromptObservation,
}

enum ResponseAction {
    Directive(super::directive::ModelDirective),
    Retry,
    Stop,
}

mod context;
mod finish;
mod model;
mod response;
#[cfg(test)]
mod tests;
mod tools;
use context::*;

use finish::*;
use tools::*;
