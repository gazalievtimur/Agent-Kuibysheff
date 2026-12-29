use super::*;

impl AgentEngine {
    pub(super) async fn execute_tools(
        &self,
        request: &AgentRunRequest,
        state: &mut RunState,
        iteration: u32,
        calls: Vec<ToolCallDirective>,
    ) -> () {
        let model_prefix =
            HISTORY_PREFIX_LEN.saturating_add(usize::from(!request.pinned_files.is_empty()));
        let AgentRunRequest {
            limits,
            history,
            cancel,
            events,
            ..
        } = request;
        for (tool_index, tool_call) in calls.into_iter().enumerate() {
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
                        &mut state.messages,
                        &mut state.full_history,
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
                        history,
                        model_prefix,
                    );
                    continue;
                }
            };
            let qualified_tool = qualified.qualified();
            let tracked_path = home_read_path(&server, &tool, &arguments);
            if let Some(path) = tracked_path.as_deref() {
                if state.absent_paths.contains(path) {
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
                        &mut state.messages,
                        &mut state.full_history,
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
                        history,
                        model_prefix,
                    );
                    continue;
                }
            }

            if let Some(error) = placeholder_write_error(&server, &tool, &arguments) {
                warn!(
                    iteration,
                    tool = %qualified_tool,
                    "rejecting home.write of the history placeholder"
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
                    &mut state.messages,
                    &mut state.full_history,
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
                    history,
                    model_prefix,
                );
                continue;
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
                        cancel,
                        &state.metrics,
                        limits,
                        &mut state.final_result,
                        &mut state.stop_reason,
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
                            state.absent_paths.insert(path);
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
                        &mut state.messages,
                        &mut state.full_history,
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
                        history,
                        model_prefix,
                    );
                    continue;
                }
            };

            state.diag.tools_executed = state.diag.tools_executed.saturating_add(1);
            if server == "home" && tool == "write" {
                state.diag.home_write_ok = true;
            }
            if server == "home" && tool == "run" {
                state.diag.home_run_ok = true;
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
            push_message(
                &mut state.messages,
                &mut state.full_history,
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
                history,
                model_prefix,
            );
        }
    }
}

impl AgentEngine {
    pub(super) async fn log_tool_event(&self, event_type: &str, payload: Value) {
        let sink = self.loggers.mcp.as_ref().or(self.loggers.ai.as_ref());
        let Some(sink) = sink else {
            return;
        };
        if let Err(err) = sink.write_event(event_type, payload).await {
            warn!(error = ?err, event_type, "failed to write tool lifecycle log event");
        }
    }
}

pub(super) fn home_read_path(server: &str, tool: &str, arguments: &Value) -> Option<String> {
    if server != "home" || (tool != "read" && tool != "list") {
        return None;
    }
    arguments
        .get("path")
        .and_then(Value::as_str)
        .map(normalize_home_path)
}

pub(super) fn normalize_home_path(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    if normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

pub(super) fn model_tool_result(payload: Value) -> String {
    truncate_chars(&payload.to_string(), MODEL_TOOL_RESULT_MAX_CHARS)
}

/// Truncate for model context, keeping both a head and a tail so markers near
/// the end of a large tool payload (for example a `home.read` window) remain
/// visible when the payload exceeds `max_chars`.
pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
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
