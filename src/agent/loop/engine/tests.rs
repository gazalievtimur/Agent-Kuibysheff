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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
async fn native_tool_markup_is_executed_and_counted() {
    let dsml = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home.run\">\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"program\": \"python\", \"args\": [\"solution.py\"]}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
    let broken = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home\" string=\"true\">x</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
    let provider = Arc::new(ScriptedProvider {
        responses: vec![
            dsml.to_string(),
            broken.to_string(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;

    assert_eq!(output.stop_reason, StopReason::GoalReached);
    assert_eq!(output.result, "11");
    assert_eq!(
        tools.calls.lock().unwrap().as_slice(),
        &[("home".to_string(), "run".to_string())]
    );

    let ai_events = ai_sink.events();
    let recovered = ai_events
        .iter()
        .find(|(name, _)| name == "directive_recovered")
        .map(|(_, payload)| payload.clone())
        .expect("directive_recovered");
    assert_eq!(recovered["kind"], "native_tool_markup");
    assert_eq!(recovered["tool_calls"], 1);
    let failed = ai_events
        .iter()
        .find(|(name, _)| name == "directive_parse_failed")
        .map(|(_, payload)| payload.clone())
        .expect("directive_parse_failed");
    assert_eq!(failed["kind"], "native_tool_markup");
    let summary = ai_events
        .iter()
        .find(|(name, _)| name == "run_summary")
        .map(|(_, payload)| payload.clone())
        .expect("run_summary");
    assert_eq!(summary["native_markup_recovered"], 1);
    assert_eq!(summary["parse_failures"], 1);
    assert_eq!(summary["tools_executed"], 1);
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;

    assert_eq!(output.stop_reason, StopReason::LimitReached);
    assert_eq!(output.result, "Execution cancelled by user");
}

#[tokio::test]
async fn cancel_during_tool_call_emits_tool_finish() {
    check_cancel_during_tool_call(false).await;
}

#[tokio::test]
async fn cancellation_during_tool_batch_takes_priority_over_done() {
    check_cancel_during_tool_call(true).await;
}

async fn check_cancel_during_tool_call(done: bool) {
    let provider = Arc::new(ScriptedProvider {
        responses: vec![r#"{"done":false,"thought":"run","tool_calls":[{"server":"home","tool":"run","arguments":{"program":"python","args":["solution.py"]}}],"result":null}"#
            .replace("\"done\":false", &format!("\"done\":{done}"))],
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
    assert!(
        seen[1]
            .iter()
            .all(|message| message.role != ChatRole::Assistant),
        "a rejected reply must not leave an assistant turn to imitate"
    );
}

fn idle_request() -> AgentRunRequest {
    AgentRunRequest {
        prompt: "work".to_string(),
        system_prompt: "system".to_string(),
        input_files_context: String::new(),
        limits: LimitsConfig {
            max_iterations: 50,
            ..test_limits()
        },
        history: test_history(),
        cancel: RunCancel::new(),
        events: crate::agent::AgentEventTx::noop(),
        home: std::path::PathBuf::new(),
        pinned_files: Vec::new(),
        resume_messages: None,
        attachments: Vec::new(),
        attachment_note: String::new(),
    }
}

const IDLE_REPLY: &str = r#"{"done":false,"thought":"wait","tool_calls":[],"result":null}"#;
const RUN_REPLY: &str = r#"{"done":false,"thought":"run","tool_calls":[{"server":"home","tool":"run","arguments":{}}],"result":null}"#;
const DONE_REPLY: &str = r#"{"done":true,"thought":"ok","tool_calls":[],"result":"finished"}"#;

#[tokio::test]
async fn idle_reply_gets_a_hint_and_the_run_goes_on() {
    let provider = Arc::new(RecordingProvider {
        responses: vec![IDLE_REPLY.to_string(), DONE_REPLY.to_string()],
        calls: AtomicUsize::new(0),
        seen_messages: std::sync::Mutex::new(Vec::new()),
    });
    let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
    let output = engine.run(idle_request()).await;

    assert_eq!(output.stop_reason, StopReason::GoalReached);
    let seen = provider.seen_messages.lock().expect("seen");
    let last = seen[1].last().expect("hint");
    assert_eq!(last.role, ChatRole::User);
    assert!(last.content.contains("no_action"));
}

#[tokio::test]
async fn repeated_idle_replies_stop_the_run_even_between_rejected_ones() {
    let mut responses = vec!["{broken".to_string()];
    for _ in 0..IDLE_TURN_STOP_LIMIT {
        responses.push(IDLE_REPLY.to_string());
        responses.push("{broken".to_string());
    }
    let provider = Arc::new(ScriptedProvider {
        responses,
        calls: AtomicUsize::new(0),
        usage: test_usage(),
    });
    let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
    let output = engine.run(idle_request()).await;

    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(output.result, IDLE_TURN_STOP);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2 * IDLE_TURN_STOP_LIMIT as usize
    );
}

#[tokio::test]
async fn a_tool_call_resets_the_idle_count() {
    let mut responses = vec![IDLE_REPLY.to_string(); IDLE_TURN_STOP_LIMIT as usize - 1];
    responses.push(RUN_REPLY.to_string());
    responses.extend(vec![
        IDLE_REPLY.to_string();
        IDLE_TURN_STOP_LIMIT as usize - 1
    ]);
    responses.push(DONE_REPLY.to_string());
    let provider = Arc::new(ScriptedProvider {
        responses,
        calls: AtomicUsize::new(0),
        usage: test_usage(),
    });
    let tools = Arc::new(RecordingTools {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let engine = AgentEngine::new(provider, tools.clone(), Loggers::default());
    let output = engine.run(idle_request()).await;

    assert_eq!(output.stop_reason, StopReason::GoalReached);
    assert_eq!(output.result, "finished");
    assert_eq!(tools.calls.lock().expect("calls").len(), 1);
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;
    assert_eq!(output.stop_reason, StopReason::LimitReached);
    assert_eq!(output.result, "Execution cancelled by user");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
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
            attachments: Vec::new(),
            attachment_note: String::new(),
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
async fn successful_write_keeps_content_in_next_model_request() {
    let secret = "UNIQUE_WRITE_BODY_KEPT_AFTER_OK";
    let write = format!(
        "{{\"done\":false,\"thought\":\"writing\",\"tool_calls\":[{{\"server\":\"home\",\"tool\":\"write\",\"arguments\":{{\"path\":\"out/a.md\",\"content\":\"{secret}\"}}}}],\"result\":null}}"
    );
    let provider = Arc::new(RecordingProvider {
        responses: vec![
            write,
            r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
        ],
        calls: AtomicUsize::new(0),
        seen_messages: std::sync::Mutex::new(Vec::new()),
    });
    let engine = AgentEngine::new(
        provider.clone(),
        Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
        }),
        Loggers::default(),
    );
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
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;

    assert_eq!(output.result, "done");
    let seen = provider.seen_messages.lock().expect("seen");
    assert_eq!(seen.len(), 2);
    let second = seen[1]
        .iter()
        .map(|message| message.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        second.contains(secret),
        "the model must see what it wrote, or it copies a placeholder into the file"
    );
    assert!(second.contains("writing"));
}

#[tokio::test]
async fn write_of_history_placeholder_is_rejected_without_touching_disk() {
    for placeholder in [
        super::super::history::WRITE_BODY_OMITTED_NOTE,
        "[written; use home.read if needed]",
        "[omitted from history: this home.write succeeded and the file on disk holds the full text; do not rewrite it, use home.read to check]",
    ] {
        let write = json!({
            "done": false,
            "thought": "rewrite",
            "tool_calls": [{
                "server": "home",
                "tool": "write",
                "arguments": {"path": "out/a.md", "content": placeholder}
            }],
            "result": null
        })
        .to_string();
        let provider = Arc::new(RecordingProvider {
            responses: vec![
                write,
                r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
            ],
            calls: AtomicUsize::new(0),
            seen_messages: std::sync::Mutex::new(Vec::new()),
        });
        let tools = Arc::new(RecordingTools {
            calls: std::sync::Mutex::new(Vec::new()),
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
                attachments: Vec::new(),
                attachment_note: String::new(),
            })
            .await;

        assert_eq!(output.result, "done");
        assert!(tools.calls.lock().unwrap().is_empty(), "placeholder must not reach disk");
        let seen = provider.seen_messages.lock().expect("seen");
        let last = seen[1].last().expect("tool result").content.as_ref();
        assert!(last.contains("history placeholder"), "model must be told why: {last}");
    }
}

struct FailingWriteTools;

#[async_trait]
impl ToolExecutor for FailingWriteTools {
    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> Result<Value, crate::tool_api::ToolError> {
        Err(crate::tool_api::ToolError::HomeFs(
            crate::tool_api::HomeFsError::InvalidArguments {
                error: "disk full".to_string(),
            },
        ))
    }

    fn available_tools(&self) -> Vec<String> {
        vec!["home.write".to_string()]
    }
}

#[tokio::test]
async fn failed_write_keeps_content_in_history() {
    let secret = "UNIQUE_WRITE_BODY_KEPT_ON_FAILURE";
    let write = format!(
        "{{\"done\":false,\"thought\":\"writing\",\"tool_calls\":[{{\"server\":\"home\",\"tool\":\"write\",\"arguments\":{{\"path\":\"out/a.md\",\"content\":\"{secret}\"}}}}],\"result\":null}}"
    );
    let provider = Arc::new(RecordingProvider {
        responses: vec![
            write,
            r#"{"done":true,"thought":"ok","tool_calls":[],"result":"done"}"#.to_string(),
        ],
        calls: AtomicUsize::new(0),
        seen_messages: std::sync::Mutex::new(Vec::new()),
    });
    let engine = AgentEngine::new(
        provider.clone(),
        Arc::new(FailingWriteTools),
        Loggers::default(),
    );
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
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;

    assert_eq!(output.result, "done");
    let seen = provider.seen_messages.lock().expect("seen");
    let second = seen[1]
        .iter()
        .map(|message| message.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        second.contains(secret),
        "failed write must keep content for retry"
    );
}

#[tokio::test]
async fn resume_compacts_oversized_history_before_first_model_call() {
    let history = ProviderHistoryConfig {
        max_tail_messages: 30,
        max_chars: 6_000,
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
        "thought": "old thought to drop",
        "tool_calls": [{
            "server": "home",
            "tool": "read",
            "arguments": {"path": "in/big.txt"}
        }],
        "result": null
    })
    .to_string();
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
            history,
            cancel: RunCancel::new(),
            events: crate::agent::AgentEventTx::noop(),
            home: std::path::PathBuf::new(),
            pinned_files: Vec::new(),
            attachments: Vec::new(),
            attachment_note: String::new(),
            resume_messages: Some(vec![
                ChatMessage::new(ChatRole::System, "old-system"),
                ChatMessage::new(ChatRole::User, "Goal: original"),
                ChatMessage::new(ChatRole::Assistant, old_assistant),
                ChatMessage::new(ChatRole::User, big_read),
            ]),
        })
        .await;

    assert_eq!(output.result, "resumed");
    let seen = provider.seen_messages.lock().expect("seen");
    let joined = seen[0]
        .iter()
        .map(|message| message.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.contains("old thought to drop"),
        "resume must compact old thoughts before the first model call"
    );
    assert!(joined.chars().count() < 20_000);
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
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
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
    let engine = AgentEngine::new(provider.clone(), Arc::new(NoopTools), Loggers::default());
    let output = engine
        .run(AgentRunRequest {
            prompt: String::new(),
            system_prompt: "system".to_string(),
            input_files_context: String::new(),
            limits: test_limits(),
            history: test_history(),
            cancel: RunCancel::new(),
            events: crate::agent::AgentEventTx::noop(),
            home: std::path::PathBuf::new(),
            pinned_files: Vec::new(),
            resume_messages: Some(resume),
            attachments: Vec::new(),
            attachment_note: String::new(),
        })
        .await;

    assert_eq!(output.stop_reason, crate::output::StopReason::GoalReached);
    let lengths = provider.seen_lengths.lock().expect("lengths");
    assert_eq!(lengths.as_slice(), &[6, 4]);
}
