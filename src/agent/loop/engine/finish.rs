use super::*;

impl AgentEngine {
    pub(super) async fn finish_run(
        &self,
        request: &AgentRunRequest,
        mut state: RunState,
    ) -> Result<RunOutput, (AgentError, UsageReport)> {
        let AgentRunRequest { cancel, events, .. } = request;
        if !state.final_result.is_empty()
            && !cancel.is_cancelled()
            && self
                .pipeline_events
                .has_handlers(EventStage::RunBeforeOutput)
        {
            let transformed = self
                .pipeline_events
                .dispatch(
                    EventStage::RunBeforeOutput,
                    json!({ "result": state.final_result }),
                    None,
                    cancel.token(),
                )
                .await;
            let transformed = match transformed {
                Ok(payload) => payload,
                Err(err) => {
                    self.loggers
                        .persist_chat_history(&state.full_history, None)
                        .await;
                    return Err((
                        err.into(),
                        build_usage_report(&state.metrics, state.cost_tracker.report()),
                    ));
                }
            };
            state.final_result = match decode_run_before_output(transformed) {
                Ok(result) => result,
                Err(err) => {
                    self.loggers
                        .persist_chat_history(&state.full_history, None)
                        .await;
                    return Err((
                        err.into(),
                        build_usage_report(&state.metrics, state.cost_tracker.report()),
                    ));
                }
            };
        }

        let final_cost_report = state.cost_tracker.into_report();
        self.emit_run_summary(
            &state.diag,
            &state.stop_reason,
            &state.final_result,
            &final_cost_report,
        )
        .await;

        if !state.final_result.is_empty() {
            events.emit(AgentEvent::Message(state.final_result.clone()));
        }

        let tokens = state.metrics.tokens();
        let output = RunOutput {
            run_id: self.run_id.clone(),
            result: state.final_result,
            usage: UsageReport {
                iterations: state.metrics.iterations(),
                prompt_tokens: tokens.prompt_tokens,
                completion_tokens: tokens.completion_tokens,
                total_tokens: tokens.total_tokens,
                elapsed_ms: state.metrics.elapsed_ms(),
                cost: final_cost_report,
            },
            stop_reason: state.stop_reason,
            logs: self.loggers.report(),
        };
        events.emit(AgentEvent::UsageSummary(output.usage.clone()));
        self.loggers
            .persist_chat_history(&state.full_history, Some(&output))
            .await;
        Ok(output)
    }
}

impl AgentEngine {
    pub(super) async fn emit_run_summary(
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
            native_markup_recovered = diag.native_markup_recovered,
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
                    "native_markup_recovered": diag.native_markup_recovered,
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

pub(super) fn limit_name(limit: LimitExceeded) -> &'static str {
    match limit {
        LimitExceeded::Iterations => "max_iterations",
        LimitExceeded::Tokens => "max_tokens",
        LimitExceeded::Duration => "max_duration_sec",
    }
}

pub(super) fn build_usage_report(metrics: &RunMetrics, cost: RunCostReport) -> UsageReport {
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

pub(super) fn stop_reason_name(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::GoalReached => "goal_reached",
        StopReason::LimitReached => "limit_reached",
        StopReason::Error => "error",
    }
}

pub(super) fn should_stop_for_duration(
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

pub(super) fn should_stop_for_cancel(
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

pub(super) fn set_cancel_or_duration_stop(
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
