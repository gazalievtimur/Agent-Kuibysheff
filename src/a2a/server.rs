//! Compose axum routers from `a2a-server-lf` and serve the A2A HTTP endpoint.

use std::net::SocketAddr;
use std::sync::Arc;

use a2a_server::agent_card::agent_card_router;
use a2a_server::{jsonrpc, rest, DefaultRequestHandler, InMemoryTaskStore, StaticAgentCard};
use anyhow::{Context, Result};
use axum::middleware;
use axum::Router;
use tokio::signal;
use tracing::{info, warn};

use crate::a2a::auth::{require_bearer, BearerToken};
use crate::a2a::card::{
    build_static_card, default_agent_capabilities, resolve_public_url, CardOptions,
};
use crate::a2a::executor::{ExecutorConfig, KuibysheffExecutor, TaskRunner};
use crate::cli::A2aArgs;

/// Run the A2A HTTP server until the process is stopped.
///
/// # Errors
///
/// Returns when bind fails, authentication configuration is unsafe or invalid,
/// or the profile cannot be loaded.
pub async fn run_a2a_server(args: A2aArgs) -> Result<()> {
    let bind: SocketAddr = args
        .bind
        .parse()
        .with_context(|| format!("invalid --bind address `{}`", args.bind))?;

    let bearer = match args.token_env.as_deref() {
        Some(var) => Some(BearerToken::from_env(var)?),
        None => None,
    };

    validate_bind_auth(bind, bearer.is_some(), args.allow_unauthenticated_external)?;

    let public_url = resolve_public_url(&args.bind, args.public_url.as_deref());

    let config = ExecutorConfig::from_a2a_args(&args)?;

    let card_producer = Arc::new(build_static_card(&CardOptions {
        agent_id: config.paths.agent_id.clone(),
        settings_dir: config.paths.settings_dir.clone(),
        public_url: public_url.clone(),
        require_bearer: bearer.is_some(),
    })?);

    let executor = KuibysheffExecutor::new(config);
    let cancels = executor.cancels();
    let tasks = executor.tasks();
    let app = build_router(executor, card_producer, bearer);

    info!(
        agent = %args.identity.agent,
        %bind,
        %public_url,
        "starting A2A server"
    );
    info!(
        card = %format!("{public_url}/.well-known/agent-card.json"),
        jsonrpc = %format!("{public_url}/jsonrpc"),
        rest = %format!("{public_url}/rest"),
        "A2A endpoints"
    );

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind A2A listener on {bind}"))?;

    if !bind.ip().is_loopback() && args.token_env.is_none() {
        warn!(%bind, "A2A authentication disabled by --allow-unauthenticated-external");
    }

    let shutdown = async move {
        if signal::ctrl_c().await.is_err() {
            return;
        }
        info!("A2A shutdown requested, cancelling in-flight tasks");
        {
            let guard = cancels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for cancel in guard.values() {
                cancel.cancel();
            }
        }
        {
            tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .abort_all();
        }
    };

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .context("A2A HTTP server exited with error")?;
    Ok(())
}

fn validate_bind_auth(bind: SocketAddr, has_token: bool, allow_external: bool) -> Result<()> {
    if !bind.ip().is_loopback() && !has_token && !allow_external {
        anyhow::bail!(
            "A2A non-loopback address {bind} requires --token-env with a non-empty token; \
             use a loopback --bind address or explicitly opt in with --allow-unauthenticated-external"
        );
    }
    Ok(())
}

/// Build the axum application (card + JSON-RPC + REST).
pub fn build_router<R: TaskRunner>(
    executor: KuibysheffExecutor<R>,
    card_producer: Arc<StaticAgentCard>,
    bearer: Option<BearerToken>,
) -> Router {
    let handler = Arc::new(
        DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
            .with_capabilities(default_agent_capabilities()),
    );

    let mut rpc = Router::new()
        .nest("/jsonrpc", jsonrpc::jsonrpc_router(handler.clone()))
        .nest("/rest", rest::rest_router(handler));

    if let Some(token) = bearer {
        rpc = rpc.layer(middleware::from_fn_with_state(token, require_bearer));
    }

    rpc.merge(agent_card_router(card_producer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::executor::{ExecutorConfig, TaskRunner};
    use crate::app::AgentPromptArgs;
    use crate::output::{RunOutput, StopReason};
    use crate::project_paths::ResolvedAgentPaths;
    use a2a::{
        GetTaskRequest, Message, Part, Role, SendMessageRequest, SendMessageResponse, TaskState,
        TRANSPORT_PROTOCOL_JSONRPC,
    };
    use a2a_client::jsonrpc::JsonRpcTransportFactory;
    use a2a_client::A2AClientFactory;
    use a2a_server::StaticAgentCard;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct FakeRunner;

    #[test]
    fn bind_auth_policy() {
        for (addr, local) in [
            ("127.0.0.1:0", true),
            ("127.42.0.2:0", true),
            ("[::1]:0", true),
            ("0.0.0.0:0", false),
            ("[::]:0", false),
            ("192.168.1.2:0", false),
            ("169.254.1.2:0", false),
            ("203.0.113.1:0", false),
            ("[2001:db8::1]:0", false),
            ("[::ffff:127.0.0.1]:0", false),
        ] {
            for has_token in [false, true] {
                for allow_external in [false, true] {
                    assert_eq!(
                        validate_bind_auth(addr.parse().unwrap(), has_token, allow_external)
                            .is_ok(),
                        local || has_token || allow_external,
                        "{addr}, token={has_token}, exception={allow_external}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn unsafe_bind_fails_before_profile_loading() {
        use clap::Parser;
        let args = A2aArgs::try_parse_from([
            "a2a",
            "--project-root",
            "/missing-a2a-project",
            "--agent",
            "missing",
            "--bind",
            "0.0.0.0:0",
            "--public-url",
            "http://127.0.0.1:8787",
        ])
        .unwrap();
        let err = run_a2a_server(args).await.unwrap_err().to_string();
        assert!(err.contains("non-loopback"), "{err}");
        assert!(err.contains("--token-env"), "{err}");
    }

    #[test]
    fn invalid_token_is_not_bypassed_by_exception() {
        use clap::Parser;
        let _env = crate::test_env::lock_test_env();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for value in [None, Some(""), Some("   ")] {
            let _restore = match value {
                Some(value) => crate::test_env::EnvRestore::set("A2A_STARTUP_TEST_TOKEN", value),
                None => crate::test_env::EnvRestore::remove("A2A_STARTUP_TEST_TOKEN"),
            };
            let args = A2aArgs::try_parse_from([
                "a2a",
                "--project-root",
                "/missing-a2a-project",
                "--agent",
                "missing",
                "--bind",
                "0.0.0.0:0",
                "--token-env",
                "A2A_STARTUP_TEST_TOKEN",
                "--allow-unauthenticated-external",
            ])
            .unwrap();
            let err = runtime
                .block_on(run_a2a_server(args))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("A2A --token-env `A2A_STARTUP_TEST_TOKEN`"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn both_transports_require_bearer_and_execute_valid_requests() {
        use axum::body::{to_bytes, Body};
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;

        let app = build_router(
            KuibysheffExecutor::with_runner(test_config(), FakeRunner),
            Arc::new(test_card("http://localhost")),
            Some(BearerToken::new("secret-token")),
        );
        let message = serde_json::json!({"message": {
            "messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hi"}]
        }});
        for path in ["/jsonrpc", "/rest/message:send"] {
            let payload = if path == "/jsonrpc" {
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "SendMessage", "params": message})
            } else {
                message.clone()
            };
            for auth in [
                None,
                Some("Bearer wrong"),
                Some("Bearer secret-tokEn"),
                Some("Basic secret-token"),
                Some("Bearer "),
                Some("Bearer secret-token"),
            ] {
                let mut request = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("A2A-Version", "1.0")
                    .header(header::CONTENT_TYPE, "application/json");
                if let Some(auth) = auth {
                    request = request.header(header::AUTHORIZATION, auth);
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::from(payload.to_string())).unwrap())
                    .await
                    .unwrap();
                if auth == Some("Bearer secret-token") {
                    assert_eq!(response.status(), StatusCode::OK, "{path}");
                    let body = to_bytes(response.into_body(), 65536).await.unwrap();
                    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let result = if path == "/jsonrpc" {
                        &json["result"]
                    } else {
                        &json
                    };
                    assert_eq!(
                        result["task"]["status"]["state"], "TASK_STATE_COMPLETED",
                        "{json}"
                    );
                    assert_eq!(
                        result["task"]["status"]["message"]["parts"][0]["text"], "echo:hi",
                        "{json}"
                    );
                } else {
                    assert_eq!(
                        response.status(),
                        StatusCode::UNAUTHORIZED,
                        "{path}: {auth:?}"
                    );
                    assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
                }
            }
        }
    }

    impl TaskRunner for FakeRunner {
        async fn run(&self, args: AgentPromptArgs) -> anyhow::Result<RunOutput> {
            Ok(RunOutput {
                run_id: "fake".into(),
                result: format!("echo:{}", args.prompt),
                usage: Default::default(),
                stop_reason: StopReason::GoalReached,
                logs: Default::default(),
            })
        }
    }

    fn test_config() -> ExecutorConfig {
        ExecutorConfig {
            paths: ResolvedAgentPaths {
                project_root: PathBuf::from("/proj"),
                agent_id: "demo".into(),
                profile_dir: PathBuf::from("/proj/.kuibysheff/protected/agents/demo"),
                settings_dir: PathBuf::from("/proj/.kuibysheff/protected/agents/demo"),
                config: PathBuf::from("/proj/.kuibysheff/protected/agents/demo/agent-config.yaml"),
                home: PathBuf::from("/proj/.kuibysheff/homes/demo"),
            },
            max_iterations: None,
            max_tokens: None,
            max_duration_sec: None,
            max_cost: None,
            save_chat_history: false,
        }
    }

    fn test_card(public_url: &str) -> StaticAgentCard {
        use a2a::{AgentCard, AgentInterface, AgentSkill};
        StaticAgentCard::new(AgentCard {
            name: "demo".into(),
            description: "test agent".into(),
            version: "0.2.0".into(),
            supported_interfaces: vec![
                AgentInterface::new(format!("{public_url}/jsonrpc"), TRANSPORT_PROTOCOL_JSONRPC),
                AgentInterface::new(
                    format!("{public_url}/rest"),
                    a2a::TRANSPORT_PROTOCOL_HTTP_JSON,
                ),
            ],
            capabilities: default_agent_capabilities(),
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![AgentSkill {
                id: "demo".into(),
                name: "demo".into(),
                description: "demo".into(),
                tags: vec![],
                examples: None,
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            }],
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        })
    }

    /// Loopback HTTP client; system proxies (OS/Docker) must not intercept test traffic.
    fn test_http() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client")
    }

    /// Typed A2A client bound to the card's JSON-RPC interface.
    async fn test_a2a_client(
        card: &a2a::AgentCard,
    ) -> a2a_client::A2AClient<Box<dyn a2a_client::Transport>> {
        let http = test_http();
        let factory = A2AClientFactory::builder()
            .no_defaults()
            .register(Arc::new(JsonRpcTransportFactory::new(Some(http))))
            .build();
        factory.create_from_card(card).await.expect("a2a client")
    }

    /// Bind a loopback listener, build the router from its base URL, and serve it.
    async fn serve_app(
        make_app: impl FnOnce(&str) -> Router,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let app = make_app(&base);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            ready_tx.send(()).ok();
            let _ = axum::serve(listener, app).await;
        });
        ready_rx.await.expect("server ready");
        (base, handle)
    }

    #[tokio::test]
    async fn agent_card_and_send_message_roundtrip() {
        let (base, handle) = serve_app(|base| {
            build_router(
                KuibysheffExecutor::with_runner(test_config(), FakeRunner),
                Arc::new(test_card(base)),
                None,
            )
        })
        .await;

        let http = test_http();
        let card_resp = http
            .get(format!("{base}/.well-known/agent-card.json"))
            .send()
            .await
            .expect("card get");
        assert!(card_resp.status().is_success());
        let card: a2a::AgentCard = card_resp.json().await.expect("card json");
        assert_eq!(card.name, "demo");
        assert!(card
            .supported_interfaces
            .iter()
            .any(|i| i.url.contains("/jsonrpc")));

        let client = test_a2a_client(&card).await;

        let resp = client
            .send_message(&SendMessageRequest {
                message: Message::new(Role::User, vec![Part::text("hello")]),
                configuration: None,
                metadata: None,
                tenant: None,
            })
            .await
            .expect("send");

        let task_id = match resp {
            SendMessageResponse::Task(task) => {
                assert_eq!(task.status.state, TaskState::Completed);
                assert_eq!(
                    task.status.message.as_ref().and_then(|m| m.text()),
                    Some("echo:hello")
                );
                task.id
            }
            other => panic!("expected Task, got {other:?}"),
        };

        let got = client
            .get_task(&GetTaskRequest {
                id: task_id,
                history_length: None,
                tenant: None,
            })
            .await
            .expect("get");
        assert_eq!(got.status.state, TaskState::Completed);

        handle.abort();
    }

    #[tokio::test]
    async fn bearer_rejects_unauthenticated_rpc() {
        let token = BearerToken::new("secret-token");
        let (base, handle) = serve_app(|base| {
            build_router(
                KuibysheffExecutor::with_runner(test_config(), FakeRunner),
                Arc::new(test_card(base)),
                Some(token),
            )
        })
        .await;

        let http = test_http();
        // Card stays public.
        let card_status = http
            .get(format!("{base}/.well-known/agent-card.json"))
            .send()
            .await
            .expect("card")
            .status();
        assert!(card_status.is_success());

        // RPC without token → 401.
        let rpc_status = http
            .post(format!("{base}/jsonrpc"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "SendMessage",
                "params": {
                    "message": {
                        "messageId": "m1",
                        "role": "ROLE_USER",
                        "parts": [{"text": "hi"}]
                    }
                }
            }))
            .send()
            .await
            .expect("rpc")
            .status();
        assert_eq!(rpc_status, reqwest::StatusCode::UNAUTHORIZED);

        handle.abort();
    }

    #[tokio::test]
    async fn bearer_accepts_authenticated_rpc() {
        let token = BearerToken::new("secret-token");
        let (base, handle) = serve_app(|base| {
            build_router(
                KuibysheffExecutor::with_runner(test_config(), FakeRunner),
                Arc::new(test_card(base)),
                Some(token),
            )
        })
        .await;

        let http = test_http();
        let rpc_status = http
            .post(format!("{base}/jsonrpc"))
            .header("Authorization", "Bearer secret-token")
            .header("A2A-Version", "1.0")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "SendMessage",
                "params": {
                    "message": {
                        "messageId": "m1",
                        "role": "ROLE_USER",
                        "parts": [{"text": "hi"}]
                    }
                }
            }))
            .send()
            .await
            .expect("rpc")
            .status();
        assert!(
            rpc_status.is_success(),
            "expected success, got {rpc_status}"
        );

        handle.abort();
    }
}
