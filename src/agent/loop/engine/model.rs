use super::*;

impl AgentEngine {
    pub(super) async fn request_model(
        &self,
        request: &AgentRunRequest,
        state: &mut RunState,
        iteration: u32,
    ) -> Result<Option<crate::provider::ModelResponse>, (AgentError, UsageReport)> {
        let AgentRunRequest { limits, cancel, .. } = request;
        let protected_prefix =
            super::HISTORY_PREFIX_LEN.saturating_add(usize::from(!request.pinned_files.is_empty()));
        let mut overflow_retried = false;
        let accounted = loop {
            super::super::history::maybe_prune_for_context(
                &mut state.messages,
                &request.history,
                protected_prefix,
                &state.prompt_observation,
            );
            let provider_snapshot = if overflow_retried {
                None
            } else {
                match self.context_snapshot(state, iteration, cancel).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => return Err(error),
                }
            };
            if let Err(error) = super::context::verify_sent_attachments(
                &request.home,
                provider_snapshot.as_deref().unwrap_or(&state.messages),
            ) {
                return Err((
                    error,
                    build_usage_report(&state.metrics, state.cost_tracker.report()),
                ));
            }
            let accounted = tokio::select! {
                biased;
                () = cancel.token().cancelled() => {
                    set_cancel_or_duration_stop(
                        cancel,
                        &state.metrics,
                        limits,
                        &mut state.final_result,
                        &mut state.stop_reason,
                    );
                    return Ok(None);
                }
                completion = self.model.complete_accounted(
                    provider_snapshot.as_deref().unwrap_or(&state.messages),
                ) => completion,
            };
            match accounted {
                Err(failure) if !overflow_retried && is_context_overflow(&failure.error) => {
                    overflow_retried = true;
                    self.record_provider_failure(state, iteration, &failure)
                        .await;
                    super::super::history::emergency_prune_context(
                        &mut state.messages,
                        &request.history,
                        protected_prefix,
                        &state.prompt_observation,
                    );
                    continue;
                }
                other => break other,
            }
        };
        let (mut completion, attempts) = match accounted {
            Ok(accounted) => (accounted.response, accounted.attempts),
            Err(failure) => {
                let attachment_rejected =
                    matches!(failure.error, crate::provider::Error::Attachments { .. });
                let cost_start = state.cost_tracker.request_count();
                for attempt in &failure.attempts {
                    let resolution = self.billing_resolver.resolve(attempt).await;
                    state.cost_tracker.record(iteration, attempt, resolution);
                }
                let attempt_costs = state.cost_tracker.requests_since(cost_start);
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
                if !attachment_rejected {
                    self.loggers
                        .persist_chat_history(&state.full_history, None)
                        .await;
                }
                return Err((
                    failure.error.into(),
                    build_usage_report(&state.metrics, state.cost_tracker.report()),
                ));
            }
        };
        let cost_start = state.cost_tracker.request_count();
        for attempt in &attempts {
            let resolution = self.billing_resolver.resolve(attempt).await;
            state.cost_tracker.record(iteration, attempt, resolution);
        }
        state.metrics.add_tokens(completion.usage);
        state
            .prompt_observation
            .observe(&state.messages, completion.usage.prompt_tokens);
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
                    self.loggers
                        .persist_chat_history(&state.full_history, None)
                        .await;
                    return Err((
                        err.into(),
                        build_usage_report(&state.metrics, state.cost_tracker.report()),
                    ));
                }
            };
            completion.content = match decode_model_after_response(transformed) {
                Ok(content) => content,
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
        let attempt_costs = state.cost_tracker.requests_since(cost_start);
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
        Ok(Some(completion))
    }

    async fn context_snapshot(
        &self,
        state: &RunState,
        iteration: u32,
        cancel: &crate::agent::RunCancel,
    ) -> Result<Option<Vec<ChatMessage>>, (AgentError, UsageReport)> {
        if !self
            .pipeline_events
            .has_handlers(EventStage::ContextBeforeModel)
        {
            return Ok(None);
        }
        let transformed = self
            .pipeline_events
            .dispatch(
                EventStage::ContextBeforeModel,
                super::context::messages_for_event(&state.messages),
                Some(iteration),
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
        match decode_context_before_model(&state.messages, transformed) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(err) => {
                self.loggers
                    .persist_chat_history(&state.full_history, None)
                    .await;
                Err((
                    err.into(),
                    build_usage_report(&state.metrics, state.cost_tracker.report()),
                ))
            }
        }
    }

    async fn record_provider_failure(
        &self,
        state: &mut RunState,
        iteration: u32,
        failure: &crate::provider::AccountedProviderError,
    ) {
        let cost_start = state.cost_tracker.request_count();
        for attempt in &failure.attempts {
            let resolution = self.billing_resolver.resolve(attempt).await;
            state.cost_tracker.record(iteration, attempt, resolution);
        }
        let attempt_costs = state.cost_tracker.requests_since(cost_start);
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
}

fn is_context_overflow(error: &crate::provider::Error) -> bool {
    match error {
        crate::provider::Error::HttpStatus { status, body } => {
            super::super::history::is_context_overflow_body(status.as_u16(), body)
        }
        _ => false,
    }
}
