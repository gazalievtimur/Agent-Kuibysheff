use super::*;

impl AgentEngine {
    pub(super) async fn process_response(
        &self,
        request: &AgentRunRequest,
        state: &mut RunState,
        iteration: u32,
        content: &str,
    ) -> ResponseAction {
        let model_prefix =
            HISTORY_PREFIX_LEN.saturating_add(usize::from(!request.pinned_files.is_empty()));
        let AgentRunRequest {
            history, events, ..
        } = request;
        let parsed = match parse_directive(content) {
            Ok(v) => {
                state.missing_raw_body_streak = 0;
                v
            }
            Err(err) => {
                state.diag.parse_failures = state.diag.parse_failures.saturating_add(1);
                if err.kind() == DirectiveFailureKind::MissingRawBody {
                    state.missing_raw_body_streak = state.missing_raw_body_streak.saturating_add(1);
                } else {
                    state.missing_raw_body_streak = 0;
                }
                let content_len = content.len();
                let approx_json_objects = approx_json_object_count(content);
                let preview = content_preview(content, 200);
                warn!(
                    iteration,
                    error = %err,
                    kind = err.kind().as_str(),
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
                                "kind": err.kind().as_str(),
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
                // The rejected reply leaves no assistant entry: models copy their own
                // earlier turns, and a stand-in directive gets repeated as an answer.
                push_message(
                    &mut state.messages,
                    &mut state.full_history,
                    ChatMessage::new(
                        ChatRole::User,
                        json!({
                            "parse_error": err.to_string(),
                            "hint": err.hint()
                        })
                        .to_string(),
                    ),
                    history,
                    model_prefix,
                );
                if state.missing_raw_body_streak >= MISSING_RAW_BODY_STOP_LIMIT {
                    state.final_result = MISSING_RAW_BODY_STOP.to_string();
                    state.stop_reason = StopReason::Error;
                    return ResponseAction::Stop;
                }
                return ResponseAction::Retry;
            }
        };
        if parsed.recovered_native_markup {
            state.diag.native_markup_recovered =
                state.diag.native_markup_recovered.saturating_add(1);
            let tool_calls = parsed.directive.tool_calls.len();
            warn!(
                iteration,
                tool_calls, "native tool-call markup recovered into the JSON directive"
            );
            if let Some(ai_log) = &self.loggers.ai {
                if let Err(log_err) = ai_log
                    .write_event(
                        "directive_recovered",
                        json!({
                            "iteration": iteration,
                            "kind": DirectiveFailureKind::NativeToolMarkup.as_str(),
                            "tool_calls": tool_calls,
                            "content_len": content.len(),
                            "preview": content_preview(content, 200),
                        }),
                    )
                    .await
                {
                    warn!(
                        iteration,
                        error = ?log_err,
                        "AI audit log write failed for directive_recovered; continuing run"
                    );
                }
            }
        }
        let directive = parsed.directive;

        push_message(
            &mut state.messages,
            &mut state.full_history,
            ChatMessage::new(ChatRole::Assistant, parsed.json_text),
            history,
            model_prefix,
        );

        if let Some(thought) = directive.thought.as_deref() {
            if !thought.trim().is_empty() {
                events.emit(AgentEvent::Thought(thought.to_string()));
            }
        }

        if !directive.tool_calls.is_empty() {
            state.idle_turns = 0;
        } else if !directive.done {
            return self
                .handle_idle_turn(state, iteration, history, model_prefix)
                .await;
        }

        ResponseAction::Directive(directive)
    }

    /// A valid directive that neither calls a tool nor finishes: tell the model,
    /// and stop once it keeps doing so.
    async fn handle_idle_turn(
        &self,
        state: &mut RunState,
        iteration: u32,
        history: &ProviderHistoryConfig,
        model_prefix: usize,
    ) -> ResponseAction {
        state.idle_turns = state.idle_turns.saturating_add(1);
        let idle_turns = state.idle_turns;
        warn!(
            iteration,
            idle_turns, "reply has no tool call and is not done"
        );
        if let Some(ai_log) = &self.loggers.ai {
            if let Err(log_err) = ai_log
                .write_event(
                    "directive_idle",
                    json!({ "iteration": iteration, "idle_turns": idle_turns }),
                )
                .await
            {
                warn!(
                    iteration,
                    error = ?log_err,
                    "AI audit log write failed for directive_idle; continuing run"
                );
            }
        }
        push_message(
            &mut state.messages,
            &mut state.full_history,
            ChatMessage::new(
                ChatRole::User,
                json!({ "no_action": IDLE_TURN_HINT }).to_string(),
            ),
            history,
            model_prefix,
        );
        if idle_turns >= IDLE_TURN_STOP_LIMIT {
            state.final_result = IDLE_TURN_STOP.to_string();
            state.stop_reason = StopReason::Error;
            return ResponseAction::Stop;
        }
        ResponseAction::Retry
    }
}
