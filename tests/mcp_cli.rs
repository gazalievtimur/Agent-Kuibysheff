use std::path::Path;
use std::process::Output;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kbshff"));
    command.current_dir(root);
    command.kill_on_drop(true);
    command
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn init(root: &Path) {
    let output = cli(root)
        .args(["init", "--project-root", ".", "demo"])
        .output()
        .await
        .expect("run init");
    assert_success(&output);
}

#[tokio::test]
async fn check_url_reports_auth_challenge_without_login() {
    let root = tempfile::tempdir().expect("project");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(401)
                .append_header("www-authenticate", "Basic realm=\"test\"")
                .append_header(
                    "www-authenticate",
                    r#"Bearer resource_metadata="https://example.test/metadata", scope="tools:read""#,
                )
                .set_body_string("private response"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let output = cli(root.path())
        .args(["mcp", "check", "--url", &format!("{}/mcp", server.uri())])
        .output()
        .await
        .expect("check endpoint");
    assert!(!output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(result["status"], "authorization_required");
    assert_eq!(result["http_status"], 401);
    assert_eq!(result["auth_schemes"], json!(["basic", "bearer"]));
    assert_eq!(result["scopes"], json!(["tools:read"]));
    assert_eq!(result["resource_metadata"], "https://example.test/metadata");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private response"));
}

#[tokio::test]
async fn check_distinguishes_insufficient_scope_and_timeout() {
    let root = tempfile::tempdir().expect("project");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/restricted"))
        .respond_with(ResponseTemplate::new(403).insert_header(
            "www-authenticate",
            r#"Bearer error="insufficient_scope", scope="tools:write""#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
        .mount(&server)
        .await;

    for (endpoint, status) in [("restricted", "insufficient_scope"), ("slow", "timeout")] {
        let output = cli(root.path())
            .args([
                "mcp",
                "check",
                "--url",
                &format!("{}/{endpoint}", server.uri()),
                "--timeout-ms",
                "500",
            ])
            .output()
            .await
            .expect("check endpoint");
        assert!(!output.status.success());
        let result: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)));
        assert_eq!(result["status"], status);
        if endpoint == "restricted" {
            assert_eq!(result["scopes"], json!(["tools:write"]));
        }
    }
}

#[tokio::test]
async fn check_saved_server_resolves_profile_token_and_closes_session() {
    let root = tempfile::tempdir().expect("project");
    init(root.path()).await;
    let server = MockServer::start().await;
    const KEY: &str = "KBSHFF_MCP_CLI_TEST_TOKEN";
    const TOKEN: &str = "test-token";
    let profile = root.path().join(".kuibysheff/protected/agents/demo");
    std::fs::write(profile.join(".env"), format!("{KEY}={TOKEN}\n")).expect("write profile env");

    let added = cli(root.path())
        .args([
            "config",
            "--project-root",
            ".",
            "--agent",
            "demo",
            "mcp",
            "add",
            "--name",
            "remote",
            "--url",
            &format!("{}/mcp", server.uri()),
            "--bearer-token-env",
            KEY,
        ])
        .output()
        .await
        .expect("add HTTP server");
    assert_success(&added);
    let config = std::fs::read_to_string(profile.join("agent-config.yaml")).expect("read profile");
    assert!(config.contains(KEY));
    assert!(!config.contains(TOKEN));

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("authorization", "Bearer test-token"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "check-session")
                .set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"protocolVersion": "2025-11-25", "capabilities": {}, "serverInfo": {"name": "test", "version": "1"}}
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("mcp-session-id", "check-session"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .and(header("mcp-session-id", "check-session"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let output = cli(root.path())
        .env_remove(KEY)
        .args([
            "mcp",
            "check",
            "--server",
            "remote",
            "--project-root",
            ".",
            "--agent",
            "demo",
        ])
        .output()
        .await
        .expect("check saved server");
    assert_success(&output);
    let result: Value = serde_json::from_slice(&output.stdout).expect("result JSON");
    assert_eq!(result["status"], "ready");
    assert_eq!(result["protocol_version"], "2025-11-25");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
}

#[tokio::test]
async fn setting_timeout_preserves_saved_oauth_and_required_flag() {
    let root = tempfile::tempdir().expect("project");
    init(root.path()).await;
    let added = cli(root.path())
        .args([
            "config",
            "--project-root",
            ".",
            "--agent",
            "demo",
            "mcp",
            "add",
            "--name",
            "remote",
            "--url",
            "https://example.test/mcp",
            "--oauth-client-id",
            "client",
            "--oauth-client-secret-env",
            "CLIENT_SECRET",
            "--oauth-scope",
            "tools:read",
        ])
        .output()
        .await
        .expect("add OAuth server");
    assert_success(&added);
    let config = root
        .path()
        .join(".kuibysheff/protected/agents/demo/agent-config.yaml");
    let mut profile: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&config).expect("profile")).expect("YAML");
    let server = &mut profile["mcp"][0];
    server["required"] = serde_yaml::Value::Bool(false);
    let expected_auth = server["auth"].clone();
    assert_eq!(expected_auth["client_id"].as_str(), Some("client"));
    std::fs::write(&config, serde_yaml::to_string(&profile).expect("YAML")).expect("save profile");

    let updated = cli(root.path())
        .args([
            "config",
            "--project-root",
            ".",
            "--agent",
            "demo",
            "mcp",
            "set",
            "remote",
            "--timeout-ms",
            "1200",
        ])
        .output()
        .await
        .expect("set timeout");
    assert_success(&updated);
    let profile: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(config).expect("profile")).expect("YAML");
    let server = &profile["mcp"][0];
    assert_eq!(server["timeout_ms"].as_u64(), Some(1_200));
    assert_eq!(server["required"].as_bool(), Some(false));
    assert_eq!(server["auth"], expected_auth);
}
