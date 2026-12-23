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
    emergency_prune_context, is_context_overflow_body, maybe_prune_for_context,
    prune_message_history, push_message, PromptObservation, HISTORY_PREFIX_LEN,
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

const REJECTED_ASSISTANT: &str =
    r#"{"done":false,"thought":"previous reply was not executed","tool_calls":[],"result":null}"#;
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
        request: AgentRunRequest,
    ) -> Result<RunOutput, (AgentError, UsageReport)> {
        let AgentRunRequest {
            prompt,
            system_prompt,
            input_files_context,
            limits,
            history,
            cancel,
            events,
            home,
            pinned_files,
            resume_messages,
        } = request;

        let available_tools = self.tools.available_tools();
        let mut messages = initial_messages(
            &prompt,
            system_prompt,
            &input_files_context,
            &available_tools,
            resume_messages,
        );
        let mut full_history = messages.clone();
        let mut metrics = RunMetrics::new();
        let mut cost_tracker =
            RunCostTracker::new(self.billing_currency.clone(), limits.max_cost.clone()).map_err(
                |error| {
                    (
                        error.into(),
                        build_usage_report(&metrics, RunCostReport::default()),
                    )
                },
            )?;
        let mut final_result = String::new();
        let mut stop_reason = StopReason::LimitReached;
        let mut diag = RunDiagnostics::default();
        let mut absent_paths: HashSet<String> = HashSet::new();
        let mut missing_raw_body_streak: u32 = 0;
        let model_prefix = HISTORY_PREFIX_LEN.saturating_add(usize::from(!pinned_files.is_empty()));
        let mut prompt_observation = PromptObservation::default();

        // Align hard deadline with RunMetrics wall clock (not composition-root setup time).
        cancel.arm_deadline(Duration::from_secs(limits.max_duration_sec));

        'run: loop {
            if !pinned_files.is_empty() {
                let pinned = tokio::select! {
                    biased;
                    () = cancel.token().cancelled() => {
                        set_cancel_or_duration_stop(
                            &cancel, &metrics, &limits,
                            &mut final_result, &mut stop_reason,
                        );
                        break;
                    }
                    result = load_pinned_message(&home, &pinned_files, &cancel) => {
                        result.unwrap_or_else(|error| {
                            warn!(kind = %error.kind(), "failed to refresh pinned context");
                            format!("{PINNED_HEADER}\n(unavailable: {})\n", error.kind())
                        })
                    }
                };
                upsert_pinned_message(&mut messages, &pinned);
            }
            if should_stop_for_duration(&metrics, &limits, &mut final_result, &mut stop_reason) {
                break;
            }
            if should_stop_for_cancel(
                &cancel,
                &metrics,
                &limits,
                &mut final_result,
                &mut stop_reason,
            ) {
                break;
            }
            if cost_tracker.limit_hit() {
                final_result = "Execution stopped due to limit: max_cost".to_string();
                stop_reason = StopReason::LimitReached;
                break;
            }
            match metrics.pre_step_check(&limits) {
                Ok(()) => {}
                Err(limit) => {
                    final_result = format!("Execution stopped due to limit: {}", limit_name(limit));
                    stop_reason = StopReason::LimitReached;
                    break;
                }
            }
            metrics.begin_iteration();
            let iteration = metrics.iterations();

            let mut overflow_retried = false;
            let accounted = loop {
                maybe_prune_for_context(&mut messages, &history, model_prefix, &prompt_observation);
                // After an overflow cut, send the pruned window as is: the
                // pipeline snapshot was built from the window the provider refused.
                let provider_snapshot = if !overflow_retried
                    && self
                        .pipeline_events
                        .has_handlers(EventStage::ContextBeforeModel)
                {
                    let transformed = self
                        .pipeline_events
                        .dispatch(
                            EventStage::ContextBeforeModel,
                            json!({ "messages": &messages }),
                            Some(iteration),
                            cancel.token(),
                        )
                        .await;
                    let transformed = match transformed {
                        Ok(payload) => payload,
                        Err(err) => {
                            self.loggers.persist_chat_history(&full_history, None).await;
                            return Err((
                                err.into(),
                                build_usage_report(&metrics, cost_tracker.report()),
                            ));
                        }
                    };
                    match decode_context_before_model(&messages, transformed) {
                        Ok(snapshot) => Some(snapshot),
                        Err(err) => {
                            self.loggers.persist_chat_history(&full_history, None).await;
                            return Err((
                                err.into(),
                                build_usage_report(&metrics, cost_tracker.report()),
                            ));
                        }
                    }
                } else {
                    None
                };
                let provider_messages = provider_snapshot.as_deref().unwrap_or(&messages);
                let accounted = tokio::select! {
                    biased;
                    () = cancel.token().cancelled() => {
                        set_cancel_or_duration_stop(
                            &cancel,
                            &metrics,
                            &limits,
                            &mut final_result,
                            &mut stop_reason,
                        );
                        break 'run;
                    }
                    completion = self.model.complete_accounted(provider_messages) => completion,
                };
                match accounted {
                    Err(failure) if !overflow_retried && is_context_overflow(&failure.error) => {
                        overflow_retried = true;
                        self.record_provider_failure(&mut cost_tracker, iteration, &failure)
                            .await;
                        emergency_prune_context(
                            &mut messages,
                            &history,
                            model_prefix,
                            &prompt_observation,
                        );
                    }
                    other => break other,
                }
            };
            let (mut completion, attempts) = match accounted {
                Ok(accounted) => (accounted.response, accounted.attempts),
                Err(failure) => {
                    self.record_provider_failure(&mut cost_tracker, iteration, &failure)
                        .await;
                    self.loggers.persist_chat_history(&full_history, None).await;
                    return Err((
                        failure.error.into(),
                        build_usage_report(&metrics, cost_tracker.report()),
                    ));
                }
            };
            let cost_start = cost_tracker.request_count();
            for attempt in &attempts {
                let resolution = self.billing_resolver.resolve(attempt).await;
                cost_tracker.record(iteration, attempt, resolution);
            }
            metrics.add_tokens(completion.usage);
            prompt_observation.observe(&messages, completion.usage.prompt_tokens);
            if self
                .pipeline_events
                .has_handlers(EventStage::ModelAfterResponse)
            {
                let transformed = self
                    .pipeline_events
                    .dispatch(
                        EventStage::ModelAfterResponse,
                        json!({ "content": completion.content }),
                        Some(iteration),
                        cancel.token(),
                    )
                    .await;
                let transformed = match transformed {
                    Ok(payload) => payload,
                    Err(err) => {
                        self.loggers.persist_chat_history(&full_history, None).await;
                        return Err((
                            err.into(),
                            build_usage_report(&metrics, cost_tracker.report()),
                        ));
                    }
                };
                completion.content = match decode_model_after_response(transformed) {
                    Ok(content) => content,
                    Err(err) => {
                        self.loggers.persist_chat_history(&full_history, None).await;
                        return Err((
                            err.into(),
                            build_usage_report(&metrics, cost_tracker.report()),
                        ));
                    }
                };
            }
            let attempt_costs = cost_tracker.requests_since(cost_start);
            if let Some(ai_log) = &self.loggers.ai {
                if let Err(err) = ai_log
                    .write_event(
                        "ai_completion",
                        json!({
                            "run_id": self.run_id,
                            "iteration": iteration,
                            "content": completion.content,
                            "usage": completion.usage,
                            "provider_attempts": attempts,
                            "costs": attempt_costs,
                        }),
                    )
                    .await
                {
                    warn!(
                        iteration,
                        error = ?err,
                        "AI audit log write failed after successful completion; continuing run"
                    );
                }
            }
            if metrics.tokens_limit_hit(&limits) {
                final_result = "Execution stopped due to limit: max_tokens".to_string();
                stop_reason = StopReason::LimitReached;
                break;
            }
            if cost_tracker.limit_hit() {
                final_result = "Execution stopped due to limit: max_cost".to_string();
                stop_reason = StopReason::LimitReached;
                break;
            }
            if should_stop_for_duration(&metrics, &limits, &mut final_result, &mut stop_reason) {
                break;
            }
            if should_stop_for_cancel(
                &cancel,
                &metrics,
                &limits,
                &mut final_result,
                &mut stop_reason,
            ) {
                break;
            }

            let parsed = match parse_directive(&completion.content) {
                Ok(v) => {
                    missing_raw_body_streak = 0;
                    v
                }
                Err(err) => {
                    diag.parse_failures = diag.parse_failures.saturating_add(1);
                    if err.kind() == DirectiveFailureKind::MissingRawBody {
                        missing_raw_body_streak = missing_raw_body_streak.saturating_add(1);
                    } else {
                        missing_raw_body_streak = 0;
                    }
                    let content_len = completion.content.len();
                    let approx_json_objects = approx_json_object_count(&completion.content);
                    let preview = content_preview(&completion.content, 200);
                    warn!(
                        iteration,
                        error = %err,
                        content_len,
                        approx_json_objects,
                        preview = %preview,
                        "directive parse failed; tool calls from this turn were not executed"
                    );
                    if let Some(ai_log) = &self.loggers.ai {
                        if let Err(log_err) = ai_log
                            .write_event(
                                "directive_parse_failed",
                                json!({
                                    "iteration": iteration,
                                    "error": err.to_string(),
                                    "content_len": content_len,
                                    "approx_json_objects": approx_json_objects,
                                    "preview": preview,
                                }),
                            )
                            .await
                        {
                            warn!(
                                iteration,
                                error = ?log_err,
                                "AI audit log write failed for directive_parse_failed; continuing run"
                            );
                        }
                    }
                    push_message(
                        &mut messages,
                        &mut full_history,
                        ChatMessage::new(ChatRole::Assistant, REJECTED_ASSISTANT.to_string()),
                        &history,
                        model_prefix,
                    );
                    push_message(
                        &mut messages,
                        &mut full_history,
                        ChatMessage::new(
                            ChatRole::User,
                            json!({
                                "parse_error": err.to_string(),
                                "hint": err.hint()
                            })
                            .to_string(),
                        ),
                        &history,
                        model_prefix,
                    );
                    if missing_raw_body_streak >= MISSING_RAW_BODY_STOP_LIMIT {
                        final_result = MISSING_RAW_BODY_STOP.to_string();
                        stop_reason = StopReason::Error;
                        break;
                    }
                    continue;
                }
            };
            let directive = parsed.directive;

            push_message(
                &mut messages,
                &mut full_history,
                ChatMessage::new(ChatRole::Assistant, parsed.json_text),
                &history,
                model_prefix,
            );

            if let Some(thought) = directive.thought.as_deref() {
                if !thought.trim().is_empty() {
                    events.emit(AgentEvent::Thought(thought.to_string()));
                }
            }

            for (tool_index, tool_call) in directive.tool_calls.into_iter().enumerate() {
                let tool_call_id = format!("tc-{iteration}-{tool_index}");
                let ToolCallDirective {
                    server,
                    tool,
                    arguments,
                } = tool_call;
                let qualified = match QualifiedTool::new(&server, &tool) {
                    Ok(qualified) => qualified,
                    Err(reason) => {
                        warn!(
                            iteration,
                            server = %server,
                            tool = %tool,
                            error = %reason,
                            "tool call name rejected; returning error to the model"
                        );
                        self.log_tool_event(
                            "tool_call_failed",
                            json!({
                                "iteration": iteration,
                                "server": server,
                                "tool": tool,
                                "ok": false,
                                "error": reason,
                            }),
                        )
                        .await;
                        events.emit(AgentEvent::ToolStart {
                            id: tool_call_id.clone(),
                            server: server.clone(),
                            tool: tool.clone(),
                            arguments,
                        });
                        events.emit(AgentEvent::ToolFinish {
                            id: tool_call_id,
                            ok: false,
                            output: json!({ "error": reason }),
                        });
                        push_message(
                            &mut messages,
                            &mut full_history,
                            ChatMessage::new(
                                ChatRole::User,
                                json!({
                                    "tool_result": {
                                        "server": server,
                                        "tool": tool,
                                        "error": reason
                                    }
                                })
                                .to_string(),
                            ),
                            &history,
                            model_prefix,
                        );
                        continue;
                    }
                };
                let qualified_tool = qualified.qualified();
                let tracked_path = home_read_path(&server, &tool, &arguments);
                if let Some(path) = tracked_path.as_deref() {
                    if absent_paths.contains(path) {
                        let error = format!(
                            "path `{path}` is already absent in this run; do not read it again"
                        );
                        warn!(
                            iteration,
                            tool = %qualified_tool,
                            %error,
                            "skipping repeat read of a missing path"
                        );
                        self.log_tool_event(
                            "tool_call_failed",
                            json!({
                                "iteration": iteration,
                                "server": server,
                                "tool": tool,
                                "ok": false,
                                "error": error,
                            }),
                        )
                        .await;
                        events.emit(AgentEvent::ToolStart {
                            id: tool_call_id.clone(),
                            server: server.clone(),
                            tool: tool.clone(),
                            arguments: arguments.clone(),
                        });
                        events.emit(AgentEvent::ToolFinish {
                            id: tool_call_id,
                            ok: false,
                            output: json!({ "error": error }),
                        });
                        push_message(
                            &mut messages,
                            &mut full_history,
                            ChatMessage::new(
                                ChatRole::User,
                                model_tool_result(json!({
                                    "tool_result": {
                                        "server": server,
                                        "tool": tool,
                                        "error": error
                                    }
                                })),
                            ),
                            &history,
                            model_prefix,
                        );
                        continue;
                    }
                }

                self.log_tool_event(
                    "tool_call_started",
                    json!({
                        "iteration": iteration,
                        "server": server,
                        "tool": tool,
                    }),
                )
                .await;

                events.emit(AgentEvent::ToolStart {
                    id: tool_call_id.clone(),
                    server: server.clone(),
                    tool: tool.clone(),
                    arguments: arguments.clone(),
                });

                let tool_response = tokio::select! {
                    biased;
                    () = cancel.token().cancelled() => {
                        self.log_tool_event(
                            "tool_call_failed",
                            json!({
                                "iteration": iteration,
                                "server": server,
                                "tool": tool,
                                "ok": false,
                                "error": "cancelled",
                            }),
                        )
                        .await;
                        events.emit(AgentEvent::ToolFinish {
                            id: tool_call_id,
                            ok: false,
                            output: json!({ "error": "cancelled" }),
                        });
                        set_cancel_or_duration_stop(
                            &cancel,
                            &metrics,
                            &limits,
                            &mut final_result,
                            &mut stop_reason,
                        );
                        break;
                    }
                    response = self.tools.call_tool(
                        qualified.server(),
                        qualified.tool(),
                        arguments,
                    ) => response,
                };
                let tool_response = match tool_response {
                    Ok(value) => value,
                    Err(err) => {
                        if err.to_string().contains("os error 2") {
                            if let Some(path) = tracked_path.clone() {
                                absent_paths.insert(path);
                            }
                        }
                        warn!(
                            iteration,
                            tool = %qualified_tool,
                            error = %err,
                            "tool call failed; returning error to the model"
                        );
                        self.log_tool_event(
                            "tool_call_failed",
                            json!({
                                "iteration": iteration,
                                "server": server,
                                "tool": tool,
                                "ok": false,
                                "error": err.to_string(),
                            }),
                        )
                        .await;
                        events.emit(AgentEvent::ToolFinish {
                            id: tool_call_id,
                            ok: false,
                            output: json!({ "error": err.to_string() }),
                        });
                        push_message(
                            &mut messages,
                            &mut full_history,
                            ChatMessage::new(
                                ChatRole::User,
                                model_tool_result(json!({
                                    "tool_result": {
                                        "server": server,
                                        "tool": tool,
                                        "error": err.to_string()
                                    }
                                })),
                            ),
                            &history,
                            model_prefix,
                        );
                        continue;
                    }
                };

                diag.tools_executed = diag.tools_executed.saturating_add(1);
                if server == "home" && tool == "write" {
                    diag.home_write_ok = true;
                }
                if server == "home" && tool == "run" {
                    diag.home_run_ok = true;
                }
                self.log_tool_event(
                    "tool_call_finished",
                    json!({
                        "iteration": iteration,
                        "server": server,
                        "tool": tool,
                        "ok": true,
                    }),
                )
                .await;

                events.emit(AgentEvent::ToolFinish {
                    id: tool_call_id,
                    ok: true,
                    output: tool_response.clone(),
                });

                if should_stop_for_duration(&metrics, &limits, &mut final_result, &mut stop_reason)
                {
                    break;
                }
                if should_stop_for_cancel(
                    &cancel,
                    &metrics,
                    &limits,
                    &mut final_result,
                    &mut stop_reason,
                ) {
                    break;
                }
                push_message(
                    &mut messages,
                    &mut full_history,
                    ChatMessage::new(
                        ChatRole::User,
                        model_tool_result(json!({
                            "tool_result": {
                                "server": server,
                                "tool": tool,
                                "result": tool_response
                            }
                        })),
                    ),
                    &history,
                    model_prefix,
                );
            }

            if stop_reason == StopReason::LimitReached && !final_result.is_empty() {
                break;
            }

            if directive.done {
                final_result = directive
                    .result
                    .unwrap_or("Agent marked done without explicit result".to_string());
                stop_reason = StopReason::GoalReached;
                if !diag.home_run_ok {
                    warn!(
                        iterations = iteration,
                        parse_failures = diag.parse_failures,
                        tools_executed = diag.tools_executed,
                        home_write_ok = diag.home_write_ok,
                        "goal_reached without successful home.run"
                    );
                }
                info!(iterations = iteration, "agent goal reached");
                break;
            }

            prune_message_history(&mut messages, &history, model_prefix);
        }

        if !final_result.is_empty()
            && !cancel.is_cancelled()
            && self
                .pipeline_events
                .has_handlers(EventStage::RunBeforeOutput)
        {
            let transformed = self
                .pipeline_events
                .dispatch(
                    EventStage::RunBeforeOutput,
                    json!({ "result": final_result }),
                    None,
                    cancel.token(),
                )
                .await;
            let transformed = match transformed {
                Ok(payload) => payload,
                Err(err) => {
                    self.loggers.persist_chat_history(&full_history, None).await;
                    return Err((
                        err.into(),
                        build_usage_report(&metrics, cost_tracker.report()),
                    ));
                }
            };
            final_result = match decode_run_before_output(transformed) {
                Ok(result) => result,
                Err(err) => {
                    self.loggers.persist_chat_history(&full_history, None).await;
                    return Err((
                        err.into(),
                        build_usage_report(&metrics, cost_tracker.report()),
                    ));
                }
            };
        }

        let final_cost_report = cost_tracker.into_report();
        self.emit_run_summary(&diag, &stop_reason, &final_result, &final_cost_report)
            .await;

        if !final_result.is_empty() {
            events.emit(AgentEvent::Message(final_result.clone()));
        }

        let tokens = metrics.tokens();
        let output = RunOutput {
            run_id: self.run_id.clone(),
            result: final_result,
            usage: UsageReport {
                iterations: metrics.iterations(),
                prompt_tokens: tokens.prompt_tokens,
                completion_tokens: tokens.completion_tokens,
                total_tokens: tokens.total_tokens,
                elapsed_ms: metrics.elapsed_ms(),
                cost: final_cost_report,
            },
            stop_reason,
            logs: self.loggers.report(),
        };
        events.emit(AgentEvent::UsageSummary(output.usage.clone()));
        self.loggers
            .persist_chat_history(&full_history, Some(&output))
            .await;
        Ok(output)
    }

    async fn record_provider_failure(
        &self,
        cost_tracker: &mut RunCostTracker,
        iteration: u32,
        failure: &crate::provider::AccountedProviderError,
    ) {
        let cost_start = cost_tracker.request_count();
        for attempt in &failure.attempts {
            let resolution = self.billing_resolver.resolve(attempt).await;
            cost_tracker.record(iteration, attempt, resolution);
        }
        let attempt_costs = cost_tracker.requests_since(cost_start);
        if let Some(ai_log) = &self.loggers.ai {
            if let Err(error) = ai_log
                .write_event(
                    "ai_provider_failure",
                    json!({
                        "run_id": self.run_id,
                        "iteration": iteration,
                        "attempts": failure.attempts,
                        "costs": attempt_costs,
                    }),
                )
                .await
            {
                warn!(iteration, error = ?error, "AI provider failure audit write failed");
            }
        }
    }

    async fn log_tool_event(&self, event_type: &str, payload: Value) {
        let sink = self.loggers.mcp.as_ref().or(self.loggers.ai.as_ref());
        let Some(sink) = sink else {
            return;
        };
        if let Err(err) = sink.write_event(event_type, payload).await {
            warn!(error = ?err, event_type, "failed to write tool lifecycle log event");
        }
    }

    async fn emit_run_summary(
        &self,
        diag: &RunDiagnostics,
        stop_reason: &StopReason,
        final_result: &str,
        cost: &RunCostReport,
    ) {
        let done_without_home_run = *stop_reason == StopReason::GoalReached && !diag.home_run_ok;
        let stop_reason_name = stop_reason_name(stop_reason);
        let audit_write_failed = self.loggers.audit_write_failed();
        info!(
            stop_reason = stop_reason_name,
            parse_failures = diag.parse_failures,
            tools_executed = diag.tools_executed,
            home_write_ok = diag.home_write_ok,
            home_run_ok = diag.home_run_ok,
            done_without_home_run,
            audit_write_failed,
            "agent run finished"
        );
        let Some(ai_log) = &self.loggers.ai else {
            return;
        };
        if let Err(err) = ai_log
            .write_event(
                "run_summary",
                json!({
                    "run_id": self.run_id,
                    "stop_reason": stop_reason_name,
                    "result_len": final_result.len(),
                    "parse_failures": diag.parse_failures,
                    "tools_executed": diag.tools_executed,
                    "home_write_ok": diag.home_write_ok,
                    "home_run_ok": diag.home_run_ok,
                    "done_without_home_run": done_without_home_run,
                    "audit_write_failed": audit_write_failed,
                    "cost": cost,
                }),
            )
            .await
        {
            warn!(error = ?err, "failed to write run_summary log event");
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct RunDiagnostics {
    parse_failures: u32,
    tools_executed: u32,
    home_write_ok: bool,
    home_run_ok: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextBeforeModelPayload {
    messages: Vec<ChatMessage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelAfterResponsePayload {
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBeforeOutputPayload {
    result: String,
}

fn is_context_overflow(error: &crate::provider::Error) -> bool {
    match error {
        crate::provider::Error::HttpStatus { status, body } => {
            is_context_overflow_body(status.as_u16(), body)
        }
        _ => false,
    }
}

fn decode_context_before_model(
    canonical: &[ChatMessage],
    payload: Value,
) -> Result<Vec<ChatMessage>, EventMcpError> {
    let transformed: ContextBeforeModelPayload =
        serde_json::from_value(payload).map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: error.to_string(),
        })?;
    let Some(original_system) = canonical.first() else {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "canonical message list is empty".to_string(),
        });
    };
    let Some(transformed_system) = transformed.messages.first() else {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "messages must not be empty".to_string(),
        });
    };
    if !matches!(original_system.role, ChatRole::System)
        || !matches!(transformed_system.role, ChatRole::System)
        || transformed_system.content != original_system.content
    {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "the original system message must remain the first message unchanged"
                .to_string(),
        });
    }
    Ok(transformed.messages)
}

fn decode_model_after_response(payload: Value) -> Result<String, EventMcpError> {
    serde_json::from_value::<ModelAfterResponsePayload>(payload)
        .map(|value| value.content)
        .map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::ModelAfterResponse,
            reason: error.to_string(),
        })
}

fn decode_run_before_output(payload: Value) -> Result<String, EventMcpError> {
    serde_json::from_value::<RunBeforeOutputPayload>(payload)
        .map(|value| value.result)
        .map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::RunBeforeOutput,
            reason: error.to_string(),
        })
}

fn home_read_path(server: &str, tool: &str, arguments: &Value) -> Option<String> {
    if server != "home" || (tool != "read" && tool != "list") {
        return None;
    }
    arguments
        .get("path")
        .and_then(Value::as_str)
        .map(normalize_home_path)
}

fn normalize_home_path(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    if normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

fn model_tool_result(payload: Value) -> String {
    truncate_chars(&payload.to_string(), MODEL_TOOL_RESULT_MAX_CHARS)
}

/// Truncate for model context, keeping both a head and a tail so markers near
/// the end of a large tool payload (for example a `home.read` window) remain
/// visible when the payload exceeds `max_chars`.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    const MARKER: &str = "\n...[truncated for model context]...\n";
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let marker_len = MARKER.chars().count();
    let keep = max_chars.saturating_sub(marker_len);
    if keep == 0 {
        return MARKER.chars().take(max_chars).collect();
    }
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(tail_len))
        .collect();
    format!("{head}{MARKER}{tail}")
}

fn upsert_pinned_message(messages: &mut Vec<ChatMessage>, text: &str) {
    let message = ChatMessage::new(ChatRole::User, text.to_string());
    if messages.len() > HISTORY_PREFIX_LEN
        && messages[HISTORY_PREFIX_LEN]
            .content
            .as_ref()
            .starts_with(PINNED_HEADER)
    {
        messages[HISTORY_PREFIX_LEN] = message;
    } else {
        messages.insert(HISTORY_PREFIX_LEN, message);
    }
}

mod pinned;
use pinned::load_pinned_message;

fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn initial_messages(
    prompt: &str,
    system_prompt: String,
    input_files_context: &str,
    available_tools: &[String],
    resume_messages: Option<Vec<ChatMessage>>,
) -> Vec<ChatMessage> {
    if let Some(mut messages) = resume_messages.filter(|messages| !messages.is_empty()) {
        apply_current_system_prompt(&mut messages, system_prompt);
        if !prompt.trim().is_empty() {
            messages.push(ChatMessage::new(
                ChatRole::User,
                build_user_message(prompt, input_files_context, available_tools),
            ));
        }
        return messages;
    }
    let user_message = build_user_message(prompt, input_files_context, available_tools);
    vec![
        ChatMessage::new(ChatRole::System, system_prompt),
        ChatMessage::new(ChatRole::User, user_message),
    ]
}

fn apply_current_system_prompt(messages: &mut Vec<ChatMessage>, system_prompt: String) {
    if let Some(first) = messages.first_mut() {
        if first.role == ChatRole::System {
            first.content = system_prompt.into();
            return;
        }
    }
    messages.insert(0, ChatMessage::new(ChatRole::System, system_prompt));
}

fn build_user_message(
    prompt: &str,
    input_files_context: &str,
    available_tools: &[String],
) -> String {
    let attached_files = if input_files_context.is_empty() {
        "Attached input files: none".to_string()
    } else {
        format!("Attached input files (read-only context):\n{input_files_context}")
    };
    format!(
        "Goal: {prompt}\n\n{attached_files}\n\nAvailable tools: {tools}\n\nRespond with one JSON object. No markdown fences.\n\nRequired response shape:\n{{\"done\": bool, \"thought\": string, \"tool_calls\": [{{\"server\":\"home\", \"tool\":\"write\", \"arguments\": {{\"path\":\"out/file.md\", \"content\":\"file text\"}}}}], \"result\": string|null}}\n\n{agent_as_mcp}\n\nRules:\n- Use done=false and tool_calls while files still need to be written.\n- Use server=\"home\" for filesystem tools.\n- One home.write per turn.\n- Set done=true only after required files were written.\n- Never describe tool calls in plain text.",
        agent_as_mcp = AGENT_AS_MCP_BLOCK,
        tools = available_tools.join(", ")
    )
}

fn limit_name(limit: LimitExceeded) -> &'static str {
    match limit {
        LimitExceeded::Iterations => "max_iterations",
        LimitExceeded::Tokens => "max_tokens",
        LimitExceeded::Duration => "max_duration_sec",
    }
}

fn build_usage_report(metrics: &RunMetrics, cost: RunCostReport) -> UsageReport {
    let tokens = metrics.tokens();
    UsageReport {
        iterations: metrics.iterations(),
        prompt_tokens: tokens.prompt_tokens,
        completion_tokens: tokens.completion_tokens,
        total_tokens: tokens.total_tokens,
        elapsed_ms: metrics.elapsed_ms(),
        cost,
    }
}

fn stop_reason_name(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::GoalReached => "goal_reached",
        StopReason::LimitReached => "limit_reached",
        StopReason::Error => "error",
    }
}

fn should_stop_for_duration(
    metrics: &RunMetrics,
    limits: &LimitsConfig,
    final_result: &mut String,
    stop_reason: &mut StopReason,
) -> bool {
    if metrics.duration_limit_hit(limits) {
        *final_result = "Execution stopped due to limit: max_duration_sec".to_string();
        *stop_reason = StopReason::LimitReached;
        return true;
    }
    false
}

fn should_stop_for_cancel(
    cancel: &RunCancel,
    metrics: &RunMetrics,
    limits: &LimitsConfig,
    final_result: &mut String,
    stop_reason: &mut StopReason,
) -> bool {
    if cancel.is_cancelled() {
        set_cancel_or_duration_stop(cancel, metrics, limits, final_result, stop_reason);
        return true;
    }
    false
}

fn set_cancel_or_duration_stop(
    _cancel: &RunCancel,
    metrics: &RunMetrics,
    limits: &LimitsConfig,
    final_result: &mut String,
    stop_reason: &mut StopReason,
) {
    if metrics.duration_limit_hit(limits) {
        *final_result = "Execution stopped due to limit: max_duration_sec".to_string();
    } else {
        *final_result = "Execution cancelled by user".to_string();
    }
    *stop_reason = StopReason::LimitReached;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use super::*;
    use crate::limits::TokenUsage;
    use crate::logging::sink::MemoryEventSink;
    use crate::provider::ModelResponse;

    struct FailingProvider {
        calls: AtomicUsize,
        usage: TokenUsage,
    }

    #[async_trait]
    impl ModelClient for FailingProvider {
        async fn complete(
            &self,
            _messages: &[ChatMessage],
        ) -> Result<ModelResponse, crate::provider::Error> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Ok(ModelResponse {
                    content: r#"{"done":false,"thought":"x","tool_calls":[],"result":null}"#
                        .to_string(),
                    usage: self.usage,
                })
            } else {
                Err(crate::provider::Error::EmptyChoices)
            }
        }
    }

    struct ScriptedProvider {
        responses: Vec<String>,
        calls: AtomicUsize,
        usage: TokenUsage,
    }

    #[async_trait]
    impl ModelClient for ScriptedProvider {
        async fn complete(
            &self,
            _messages: &[ChatMessage],
        ) -> Result<ModelResponse, crate::provider::Error> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let content = self
                .responses
                .get(call)
                .cloned()
                .ok_or(crate::provider::Error::EmptyChoices)?;
            Ok(ModelResponse {
                content,
                usage: self.usage,
            })
        }
    }

    struct RecordingProvider {
        responses: Vec<String>,
        calls: AtomicUsize,
        seen_messages: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
    }

    #[async_trait]
    impl ModelClient for RecordingProvider {
        async fn complete(
            &self,
            messages: &[ChatMessage],
        ) -> Result<ModelResponse, crate::provider::Error> {
            self.seen_messages
                .lock()
                .expect("seen messages")
                .push(messages.to_vec());
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let content = self
                .responses
                .get(call)
                .cloned()
                .ok_or(crate::provider::Error::EmptyChoices)?;
            Ok(ModelResponse {
                content,
                usage: test_usage(),
            })
        }
    }

    #[derive(Default)]
    struct TransformingPipeline {
        context_inputs: std::sync::Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl PipelineEvents for TransformingPipeline {
        fn has_handlers(&self, _event: EventStage) -> bool {
            true
        }

        async fn dispatch(
            &self,
            event: EventStage,
            mut payload: Value,
            iteration: Option<u32>,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<Value, EventMcpError> {
            match event {
                EventStage::ContextBeforeModel => {
                    self.context_inputs
                        .lock()
                        .expect("context inputs")
                        .push(payload.clone());
                    payload["messages"][1]["content"] = json!("COMPRESSED");
                    Ok(payload)
                }
                EventStage::ModelAfterResponse => {
                    let done = iteration == Some(2);
                    Ok(json!({
                        "content": json!({
                            "done": done,
                            "thought": "repaired",
                            "tool_calls": [],
                            "result": done.then_some("answer")
                        }).to_string()
                    }))
                }
                EventStage::RunBeforeOutput => Ok(json!({
                    "result": format!("formatted: {}", payload["result"].as_str().unwrap_or(""))
                })),
            }
        }
    }

    struct NoopTools;

    #[async_trait]
    impl ToolExecutor for NoopTools {
        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            _arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            Ok(Value::Null)
        }

        fn available_tools(&self) -> Vec<String> {
            Vec::new()
        }
    }

    struct RecordingTools {
        calls: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ToolExecutor for RecordingTools {
        async fn call_tool(
            &self,
            server: &str,
            tool: &str,
            _arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            self.calls
                .lock()
                .unwrap()
                .push((server.to_string(), tool.to_string()));
            Ok(json!({"ok": true, "stdout": "11"}))
        }

        fn available_tools(&self) -> Vec<String> {
            vec!["home.write".to_string(), "home.run".to_string()]
        }
    }

    fn test_usage() -> TokenUsage {
        TokenUsage {
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
        }
    }

    fn test_limits() -> LimitsConfig {
        LimitsConfig {
            max_iterations: 10,
            max_tokens: 1_000,
            max_duration_sec: 100,
            max_cost: None,
        }
    }

    fn test_history() -> ProviderHistoryConfig {
        ProviderHistoryConfig::default()
    }

    #[test]
    fn user_message_contains_read_only_file_context() {
        let message = build_user_message(
            "review",
            "--- file: input.rs ---\ncode\n--- end file ---",
            &["home.read".to_string()],
        );

        assert!(message.contains("Goal: review"));
        assert!(message.contains("read-only context"));
        assert!(message.contains("input.rs"));
        assert!(message.contains("home.read"));
        assert!(message.contains("Agent As MCP"));
        assert!(message.contains("list_tools"));
        assert!(message.contains("describe_tool"));
        assert!(!message.contains("few hundred"));
        assert!(!message.contains("<<<FILE"));
    }

    #[tokio::test]
    async fn pipeline_transforms_provider_snapshot_response_and_final_output() {
        let provider = Arc::new(RecordingProvider {
            responses: vec!["invalid first".to_string(), "invalid second".to_string()],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let pipeline = Arc::new(TransformingPipeline::default());
        let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default())
            .with_pipeline_events(pipeline.clone());

        let output = engine
            .run(AgentRunRequest {
                prompt: "test".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        assert_eq!(output.result, "formatted: answer");

        let seen = provider.seen_messages.lock().expect("seen messages");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0][1].content.as_ref(), "COMPRESSED");
        assert_eq!(seen[1][1].content.as_ref(), "COMPRESSED");

        let context_inputs = pipeline.context_inputs.lock().expect("context inputs");
        assert_eq!(context_inputs.len(), 2);
        let second_canonical_user = context_inputs[1]["messages"][1]["content"]
            .as_str()
            .expect("canonical user content");
        assert!(second_canonical_user.contains("Goal: test"));
        assert_ne!(second_canonical_user, "COMPRESSED");
    }

    #[tokio::test]
    async fn error_path_preserves_partial_usage() {
        let usage = TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
        };
        let provider = Arc::new(FailingProvider {
            calls: AtomicUsize::new(0),
            usage,
        });
        let tools = Arc::new(NoopTools);
        let engine = AgentEngine::new(provider, tools, Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "test".to_string(),
                system_prompt: "system prompt".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::Error);
        assert_eq!(output.usage.iterations, 2);
        assert_eq!(output.usage.prompt_tokens, 10);
        assert_eq!(output.usage.completion_tokens, 5);
        assert_eq!(output.usage.total_tokens, 15);
    }

    #[tokio::test]
    async fn multi_json_parse_failure_logs_and_done_without_tools() {
        let multi = concat!(
            r#"{"done":false,"thought":"fetch","tool_calls":[{"server":"aoc","tool":"aoc_get_task","arguments":{}}],"result":null}"#,
            "\n\n",
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"solution.py","content":"print(1)"}}],"result":null}"#,
        );
        let provider = Arc::new(ScriptedProvider {
            responses: vec![
                multi.to_string(),
                r#"{"done":true,"thought":"guess","tool_calls":[],"result":"2164381"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let tools = Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let ai_sink = Arc::new(MemoryEventSink::new());
        let mcp_sink = Arc::new(MemoryEventSink::new());
        let loggers = Loggers::with_sinks(Some(ai_sink.clone()), Some(mcp_sink.clone()));
        let engine = AgentEngine::new(provider, tools.clone(), loggers);
        let output = engine
            .run(AgentRunRequest {
                prompt: "solve".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        assert_eq!(output.result, "2164381");
        assert!(tools.calls.lock().unwrap().is_empty());

        let ai_events = ai_sink.events();
        assert!(
            ai_events
                .iter()
                .any(|(name, _)| name == "directive_parse_failed"),
            "expected directive_parse_failed in ai log: {ai_events:?}"
        );
        let summary = ai_events
            .iter()
            .find(|(name, _)| name == "run_summary")
            .map(|(_, payload)| payload.clone())
            .expect("run_summary");
        assert_eq!(summary["parse_failures"], 1);
        assert_eq!(summary["tools_executed"], 0);
        assert_eq!(summary["home_run_ok"], false);
        assert_eq!(summary["done_without_home_run"], true);
        assert!(mcp_sink.events().is_empty());
    }

    #[tokio::test]
    async fn successful_home_run_is_recorded_in_summary() {
        let provider = Arc::new(ScriptedProvider {
            responses: vec![
                r#"{"done":false,"thought":"run","tool_calls":[{"server":"home","tool":"run","arguments":{"program":"python","args":["solution.py"]}}],"result":null}"#
                    .to_string(),
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"11"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let tools = Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let ai_sink = Arc::new(MemoryEventSink::new());
        let mcp_sink = Arc::new(MemoryEventSink::new());
        let loggers = Loggers::with_sinks(Some(ai_sink.clone()), Some(mcp_sink.clone()));
        let engine = AgentEngine::new(provider, tools.clone(), loggers);
        let output = engine
            .run(AgentRunRequest {
                prompt: "solve".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        assert_eq!(output.result, "11");
        assert_eq!(
            tools.calls.lock().unwrap().as_slice(),
            &[("home".to_string(), "run".to_string())]
        );

        let mcp_events = mcp_sink.events();
        assert!(mcp_events
            .iter()
            .any(|(name, _)| name == "tool_call_started"));
        assert!(mcp_events
            .iter()
            .any(|(name, _)| name == "tool_call_finished"));

        let summary = ai_sink
            .events()
            .into_iter()
            .find(|(name, _)| name == "run_summary")
            .map(|(_, payload)| payload)
            .expect("run_summary");
        assert_eq!(summary["tools_executed"], 1);
        assert_eq!(summary["home_run_ok"], true);
        assert_eq!(summary["done_without_home_run"], false);
        assert_eq!(summary["parse_failures"], 0);
        assert_eq!(summary["audit_write_failed"], false);
    }

    #[tokio::test]
    async fn audit_sink_failure_does_not_abort_run() {
        use crate::logging::sink::FailingEventSink;

        let provider = Arc::new(ScriptedProvider {
            responses: vec![
                r#"{"done":false,"thought":"run","tool_calls":[{"server":"home","tool":"run","arguments":{"program":"python","args":["solution.py"]}}],"result":null}"#
                    .to_string(),
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"11"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let tools = Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let failing: crate::logging::SharedEventSink = Arc::new(FailingEventSink::new());
        let loggers = Loggers::with_sinks(Some(failing.clone()), Some(failing));
        assert!(!loggers.audit_write_failed());
        let engine = AgentEngine::new(provider, tools.clone(), loggers.clone());
        let output = engine
            .run(AgentRunRequest {
                prompt: "solve".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        assert_eq!(output.result, "11");
        assert_eq!(tools.calls.lock().unwrap().len(), 1);
        assert!(
            loggers.audit_write_failed(),
            "failing audit sink must set audit_write_failed"
        );
    }

    struct SlowProvider;

    #[async_trait]
    impl ModelClient for SlowProvider {
        async fn complete(
            &self,
            _messages: &[ChatMessage],
        ) -> Result<ModelResponse, crate::provider::Error> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(ModelResponse {
                content: r#"{"done":true,"thought":"late","tool_calls":[],"result":"too late"}"#
                    .to_string(),
                usage: test_usage(),
            })
        }
    }

    #[tokio::test]
    async fn short_deadline_cancels_slow_provider_without_waiting() {
        let provider = Arc::new(SlowProvider);
        let tools = Arc::new(NoopTools);
        let engine = AgentEngine::new(provider, tools, Loggers::default());
        let started = std::time::Instant::now();
        let output = engine
            .run(AgentRunRequest {
                prompt: "test".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: LimitsConfig {
                    max_iterations: 10,
                    max_tokens: 1_000,
                    max_duration_sec: 1,
                    max_cost: None,
                },
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::LimitReached);
        assert!(
            output.result.contains("max_duration_sec"),
            "result was: {}",
            output.result
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run should exit on deadline, not wait for slow provider (elapsed {:?})",
            started.elapsed()
        );
    }

    struct SlowTools;

    #[async_trait]
    impl ToolExecutor for SlowTools {
        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            _arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(json!({"ok": true}))
        }

        fn available_tools(&self) -> Vec<String> {
            vec!["home.run".to_string()]
        }
    }

    #[tokio::test]
    async fn explicit_cancel_returns_cancelled_message() {
        let provider = Arc::new(SlowProvider);
        let tools = Arc::new(NoopTools);
        let engine = AgentEngine::new(provider, tools, Loggers::default());
        let cancel = RunCancel::new();
        cancel.cancel();

        let output = engine
            .run(AgentRunRequest {
                prompt: "test".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel,
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::LimitReached);
        assert_eq!(output.result, "Execution cancelled by user");
    }

    #[tokio::test]
    async fn cancel_during_tool_call_emits_tool_finish() {
        let provider = Arc::new(ScriptedProvider {
            responses: vec![r#"{"done":false,"thought":"run","tool_calls":[{"server":"home","tool":"run","arguments":{"program":"python","args":["solution.py"]}}],"result":null}"#
                .to_string()],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let tools = Arc::new(SlowTools);
        let engine = AgentEngine::new(provider, tools, Loggers::default());
        let cancel = RunCancel::new();
        let cancel_signal = cancel.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_signal.cancel();
        });

        let output = engine
            .run(AgentRunRequest {
                prompt: "test".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: LimitsConfig {
                    max_iterations: 10,
                    max_tokens: 1_000,
                    max_duration_sec: 60,
                    max_cost: None,
                },
                history: test_history(),
                cancel,
                events: crate::agent::AgentEventTx::from_sender(tx),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        let mut saw_tool_start = false;
        let mut saw_cancelled_tool_finish = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::ToolStart { .. } => saw_tool_start = true,
                AgentEvent::ToolFinish { ok, output, .. } => {
                    if !ok && output["error"] == "cancelled" {
                        saw_cancelled_tool_finish = true;
                    }
                }
                AgentEvent::UsageSummary(_) => {}
                AgentEvent::Thought(_) | AgentEvent::Message(_) => {}
            }
        }

        assert_eq!(output.stop_reason, StopReason::LimitReached);
        assert_eq!(output.result, "Execution cancelled by user");
        assert!(saw_tool_start);
        assert!(saw_cancelled_tool_finish);
    }

    struct ContentTools {
        content: std::sync::Mutex<Option<String>>,
    }

    #[async_trait]
    impl ToolExecutor for ContentTools {
        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            if let Some(text) = arguments.get("content").and_then(Value::as_str) {
                *self.content.lock().expect("content") = Some(text.to_string());
            }
            Ok(json!({"ok": true}))
        }

        fn available_tools(&self) -> Vec<String> {
            vec!["home.write".to_string()]
        }
    }

    #[tokio::test]
    async fn raw_file_body_is_passed_as_write_content() {
        let raw = concat!(
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/src/Module.bsl","body":"raw"}}],"result":null}"#,
            "\n<<<FILE\n",
            "Сообщить(\"ok\");\n",
            "FILE>>>\n",
        );
        let tools = Arc::new(ContentTools {
            content: std::sync::Mutex::new(None),
        });
        let provider = Arc::new(ScriptedProvider {
            responses: vec![
                raw.to_string(),
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"wrote"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let engine = AgentEngine::new(provider, tools.clone(), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "write".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.result, "wrote");
        assert_eq!(
            tools.content.lock().expect("content").as_deref(),
            Some("Сообщить(\"ok\");")
        );
    }

    #[tokio::test]
    async fn rejected_reply_is_not_copied_into_the_next_prompt() {
        let secret = "UNIQUE_SECRET_BODY_SHOULD_NOT_ECHO";
        let broken = format!(
            "{{\"done\":false,\"thought\":\"{secret}\",\"tool_calls\":[{{\"server\":\"home\",\"tool\":\"write\",\"arguments\":{{\"path\":\"out/a.bsl\",\"content\":\"{secret}\n\"}}}}],\"result\":null}}"
        );
        let provider = Arc::new(RecordingProvider {
            responses: vec![
                broken,
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "write".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.result, "done");
        let seen = provider.seen_messages.lock().expect("seen");
        let second = seen[1]
            .iter()
            .map(|message| message.content.as_ref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!second.contains(secret));
        assert!(second.contains("parse_error"));
    }

    #[tokio::test]
    async fn three_raw_writes_without_a_file_body_stop_the_run() {
        let raw = r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/a.bsl","body":"raw"}}],"result":null}"#;
        let tools = Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let provider = Arc::new(ScriptedProvider {
            responses: vec![raw.to_string(), raw.to_string(), raw.to_string()],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let engine = AgentEngine::new(provider.clone(), tools.clone(), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "write".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::Error);
        assert!(output.result.contains("not written"));
        assert!(output.result.contains("raw"));
        assert!(tools.calls.lock().expect("calls").is_empty());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    }

    struct MissingTools {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ToolExecutor for MissingTools {
        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            _arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::tool_api::ToolError::HomeFs(
                crate::tool_api::HomeFsError::Io {
                    operation: "canonicalize".to_string(),
                    path: "in/missing.md".to_string(),
                    source: std::io::Error::from_raw_os_error(2),
                },
            ))
        }

        fn available_tools(&self) -> Vec<String> {
            vec!["home.read".to_string()]
        }
    }

    #[tokio::test]
    async fn missing_path_is_not_read_twice() {
        let read = r#"{"done":false,"thought":"read","tool_calls":[{"server":"home","tool":"read","arguments":{"path":"in/missing.md"}}],"result":null}"#;
        let tools = Arc::new(MissingTools {
            calls: AtomicUsize::new(0),
        });
        let provider = Arc::new(ScriptedProvider {
            responses: vec![
                read.to_string(),
                read.to_string(),
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"stop"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            usage: test_usage(),
        });
        let engine = AgentEngine::new(provider, tools.clone(), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "read".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.result, "stop");
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
    }

    struct HugeTools;

    #[async_trait]
    impl ToolExecutor for HugeTools {
        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            _arguments: Value,
        ) -> Result<Value, crate::tool_api::ToolError> {
            Ok(json!({ "blob": "x".repeat(80_000) }))
        }

        fn available_tools(&self) -> Vec<String> {
            vec!["home.read".to_string()]
        }
    }

    #[tokio::test]
    async fn tool_result_in_model_history_is_truncated() {
        let provider = Arc::new(RecordingProvider {
            responses: vec![
                r#"{"done":false,"thought":"read","tool_calls":[{"server":"home","tool":"read","arguments":{"path":"in/big.txt"}}],"result":null}"#.to_string(),
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::new(provider.clone(), Arc::new(HugeTools), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "read".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: None,
            })
            .await;

        assert_eq!(output.result, "done");
        let seen = provider.seen_messages.lock().expect("seen");
        let second = seen[1]
            .iter()
            .map(|message| message.content.as_ref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(second.contains("truncated for model context"));
        assert!(second.chars().count() < 80_000);
    }

    #[test]
    fn model_tool_result_keeps_secret_near_end_of_default_home_read_window() {
        // Mirrors `DEFAULT_MAX_CHARS` in `tools::fs_home`.
        const HOME_READ_DEFAULT_CHARS: usize = 50_000;
        const NEEDLE: &str = "SECRET_TOKEN=SF_NEEDLE_oversize-run-01_TEST";
        let mut content = "a".repeat(HOME_READ_DEFAULT_CHARS - NEEDLE.len());
        content.push_str(NEEDLE);
        assert_eq!(content.chars().count(), HOME_READ_DEFAULT_CHARS);

        let payload = json!({
            "path": "in/huge.log",
            "offset": 400_000,
            "max_chars": HOME_READ_DEFAULT_CHARS,
            "content": content,
            "truncated": false,
            "next_offset": Value::Null,
        });
        let visible = model_tool_result(payload);
        assert!(
            visible.contains(NEEDLE),
            "default home.read window must remain fully visible to the model"
        );
        assert!(!visible.contains("truncated for model context"));
    }

    #[test]
    fn truncate_chars_keeps_head_and_tail_when_over_limit() {
        let head_marker = "HEAD_MARK_AAA";
        let tail_marker = "TAIL_MARK_ZZZ";
        let text = format!("{head_marker}{}{tail_marker}", "m".repeat(10_000));
        let out = truncate_chars(&text, 200);
        assert!(out.contains(head_marker));
        assert!(out.contains(tail_marker));
        assert!(out.contains("truncated for model context"));
        assert!(out.chars().count() <= 200);
    }

    #[tokio::test]
    async fn pinned_file_is_on_the_first_turn() {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::create_dir(dir.path().join("out")).expect("out");
        std::fs::write(dir.path().join("out/coder_memory.md"), "inputs_read: yes").expect("mem");
        let provider = Arc::new(RecordingProvider {
            responses: vec![
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: "go".to_string(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: dir.path().to_path_buf(),
                pinned_files: vec!["out/coder_memory.md".to_string()],
                resume_messages: None,
            })
            .await;

        assert_eq!(output.result, "done");
        let seen = provider.seen_messages.lock().expect("seen");
        let first = seen[0]
            .iter()
            .map(|message| message.content.as_ref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(first.contains("inputs_read: yes"));
    }

    #[tokio::test]
    async fn resume_messages_are_sent_to_the_model() {
        let provider = Arc::new(RecordingProvider {
            responses: vec![
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"resumed"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
        let output = engine
            .run(AgentRunRequest {
                prompt: String::new(),
                system_prompt: "fresh-system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: std::path::PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: Some(vec![
                    ChatMessage::new(ChatRole::System, "old-system"),
                    ChatMessage::new(ChatRole::User, "Goal: original"),
                    ChatMessage::new(
                        ChatRole::Assistant,
                        r#"{"done":false,"thought":"working","tool_calls":[],"result":null}"#,
                    ),
                ]),
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        assert_eq!(output.result, "resumed");
        let seen = provider.seen_messages.lock().expect("seen messages");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0][0].content.as_ref(), "fresh-system");
        assert_eq!(seen[0][1].content.as_ref(), "Goal: original");
        assert!(seen[0][2].content.contains("working"));
    }
    #[tokio::test]
    async fn cancelled_run_skips_pinned_context_and_model() {
        let provider = Arc::new(RecordingProvider {
            responses: Vec::new(),
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let cancel = RunCancel::new();
        cancel.cancel();
        let output = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default())
            .run(AgentRunRequest {
                prompt: "go".into(),
                system_prompt: "system".into(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel,
                events: crate::agent::AgentEventTx::noop(),
                home: PathBuf::from("missing-pinned-test-home"),
                pinned_files: vec!["memory".into()],
                resume_messages: None,
            })
            .await;
        assert_eq!(output.stop_reason, StopReason::LimitReached);
        assert_eq!(output.result, "Execution cancelled by user");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    struct OverflowOnceProvider {
        calls: AtomicUsize,
        seen_lengths: std::sync::Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl ModelClient for OverflowOnceProvider {
        async fn complete(
            &self,
            messages: &[ChatMessage],
        ) -> Result<ModelResponse, crate::provider::Error> {
            self.seen_lengths
                .lock()
                .expect("lengths")
                .push(messages.len());
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(crate::provider::Error::HttpStatus {
                    status: reqwest::StatusCode::BAD_REQUEST,
                    body: "This model's maximum context length is 8192 tokens".to_string(),
                })
            } else {
                Ok(ModelResponse {
                    content: r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#
                        .to_string(),
                    usage: test_usage(),
                })
            }
        }
    }

    #[tokio::test]
    async fn context_overflow_prunes_once_and_retries() {
        let provider = Arc::new(OverflowOnceProvider {
            calls: AtomicUsize::new(0),
            seen_lengths: std::sync::Mutex::new(Vec::new()),
        });
        let mut resume = vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "goal"),
        ];
        for i in 0..4 {
            resume.push(ChatMessage::new(ChatRole::User, format!("m-{i}")));
        }
        let output = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default())
            .run(AgentRunRequest {
                prompt: String::new(),
                system_prompt: "system".to_string(),
                input_files_context: String::new(),
                limits: test_limits(),
                history: test_history(),
                cancel: RunCancel::new(),
                events: crate::agent::AgentEventTx::noop(),
                home: PathBuf::new(),
                pinned_files: Vec::new(),
                resume_messages: Some(resume),
            })
            .await;

        assert_eq!(output.stop_reason, StopReason::GoalReached);
        let lengths = provider.seen_lengths.lock().expect("lengths");
        assert_eq!(lengths.as_slice(), &[6, 4]);
    }
}
