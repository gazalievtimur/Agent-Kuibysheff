//! Operator commands to check MCP HTTP connections and use configured servers.

use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::cli::{ConfigFormat, McpProbeArgs, McpProbeCommand};

use crate::config::{load_config, McpHttpConfig, McpServerConfig, McpTransport};
use crate::mcp::http_client::{HttpCheck, McpHttpClient};
use crate::mcp::McpError;
use crate::mcp::{McpIsolationContext, McpRegistry, McpToolDescriptor};
use crate::project_paths::resolve_agent_identity;

/// One MCP server after a studio discover attempt.
#[derive(Debug, Serialize)]
pub struct McpServerProbe {
    pub name: String,
    pub tools: Vec<McpToolDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of discovering tools across configured MCP servers.
#[derive(Debug, Serialize)]
pub struct McpDiscoverResult {
    pub servers: Vec<McpServerProbe>,
}

/// Successful `tools/call` from the studio probe.
#[derive(Debug, Serialize)]
pub struct McpCallResult {
    pub server: String,
    pub tool: String,
    pub result: Value,
}

fn isolation(project_root: &Path, agent_id: &str) -> McpIsolationContext {
    McpIsolationContext {
        project_root: Some(project_root.to_path_buf()),
        agent_id: agent_id.to_string(),
    }
}

fn load_mcp_configs(project_root: &Path, agent_id: &str) -> Result<Vec<McpServerConfig>, String> {
    let paths = resolve_agent_identity(project_root, agent_id, None).map_err(|e| e.to_string())?;
    let (cfg, _) = load_config(&paths.config).map_err(|e| e.to_string())?;
    Ok(cfg.mcp)
}

/// Connect each configured MCP server (or one named server) and list tool schemas.
///
/// Servers are probed independently so one failure does not hide the others.
pub async fn discover(
    project_root: &Path,
    agent_id: &str,
    server_filter: Option<&str>,
) -> Result<McpDiscoverResult, String> {
    let configs = load_mcp_configs(project_root, agent_id)?;
    if configs.is_empty() {
        return Ok(McpDiscoverResult {
            servers: Vec::new(),
        });
    }

    let targets: Vec<&McpServerConfig> = match server_filter {
        Some(name) => {
            let found: Vec<_> = configs.iter().filter(|c| c.name == name).collect();
            if found.is_empty() {
                return Err(format!(
                    "MCP server `{name}` is not in the saved agent config"
                ));
            }
            found
        }
        None => configs.iter().collect(),
    };

    let iso = isolation(project_root, agent_id);
    let mut servers = Vec::with_capacity(targets.len());

    for cfg in targets {
        let cancel = CancellationToken::new();
        match McpRegistry::connect_all_isolated(
            std::slice::from_ref(cfg),
            None,
            cancel,
            iso.clone(),
        )
        .await
        {
            Ok(registry) if !registry.skipped_notices().is_empty() => {
                let error = Some(registry.skipped_notices().join(" "));
                registry.shutdown().await;
                servers.push(McpServerProbe {
                    name: cfg.name.clone(),
                    tools: Vec::new(),
                    error,
                });
            }
            Ok(registry) => {
                let tools = match registry.list_tool_descriptors().await {
                    Ok(t) => t,
                    Err(e) => {
                        registry.shutdown().await;
                        servers.push(McpServerProbe {
                            name: cfg.name.clone(),
                            tools: Vec::new(),
                            error: Some(e.to_string()),
                        });
                        continue;
                    }
                };
                registry.shutdown().await;
                servers.push(McpServerProbe {
                    name: cfg.name.clone(),
                    tools,
                    error: None,
                });
            }
            Err(e) => {
                servers.push(McpServerProbe {
                    name: cfg.name.clone(),
                    tools: Vec::new(),
                    error: Some(e.required_failure_message()),
                });
            }
        }
    }

    Ok(McpDiscoverResult { servers })
}

/// Connect the named MCP server and invoke one tool with the given arguments.
pub async fn call_tool(
    project_root: &Path,
    agent_id: &str,
    server: &str,
    tool: &str,
    arguments: Value,
) -> Result<McpCallResult, String> {
    let configs = load_mcp_configs(project_root, agent_id)?;
    let cfg = configs
        .iter()
        .find(|c| c.name == server)
        .ok_or_else(|| format!("MCP server `{server}` is not in the saved agent config"))?
        .clone();

    let cancel = CancellationToken::new();
    let registry =
        McpRegistry::connect_all_isolated(&[cfg], None, cancel, isolation(project_root, agent_id))
            .await
            .map_err(|e| e.to_string())?;

    let result = registry.call_discovered_tool(server, tool, arguments).await;
    registry.shutdown().await;

    let result = result.map_err(|e| e.to_string())?;
    Ok(McpCallResult {
        server: server.to_string(),
        tool: tool.to_string(),
        result,
    })
}

/// Run `kbshff mcp`.
///
/// # Errors
///
/// Returns a message when the runtime, saved config, or MCP operation fails.
pub fn run(args: &McpProbeArgs) -> Result<ExitCode, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;
    runtime.block_on(run_cli(args))
}

fn cli_identity(args: &McpProbeArgs) -> Result<(&Path, &str), String> {
    let (Some(root), Some(agent)) = (args.project_root.as_deref(), args.agent.as_deref()) else {
        return Err("select a profile with `--project-root DIR --agent ID`".to_string());
    };
    Ok((root, agent))
}

async fn run_cli(args: &McpProbeArgs) -> Result<ExitCode, String> {
    match &args.command {
        McpProbeCommand::Check {
            url,
            server,
            timeout_ms,
        } => {
            let (name, config) = if let Some(name) = server {
                let (root, agent) = cli_identity(args)?;
                let saved = load_mcp_configs(root, agent)?
                    .into_iter()
                    .find(|config| config.name == *name)
                    .ok_or_else(|| {
                        format!("MCP server `{name}` is not in the saved agent config")
                    })?;
                let McpTransport::Http(config) = saved.transport else {
                    return Err(
                        "MCP check requires Streamable HTTP. Use `mcp discover` for stdio."
                            .to_string(),
                    );
                };
                (saved.name, config)
            } else {
                let url = url.as_ref().ok_or("provide `--url` or `--server`")?;
                (
                    "endpoint".to_string(),
                    McpHttpConfig {
                        url: url.clone(),
                        headers: Default::default(),
                        header_env: Default::default(),
                        bearer_token_env: None,
                        auth: None,
                    },
                )
            };
            let result = check_http(&name, &config, timeout_ms.unwrap_or(5_000)).await;
            emit_check(args.format, &result)?;
            return Ok(if result.status == CheckStatus::Ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        McpProbeCommand::Discover { server } => {
            let (root, agent) = cli_identity(args)?;
            let result = discover(root, agent, server.as_deref()).await?;
            emit_discover(args.format, &result)?;
        }
        McpProbeCommand::Call { server, tool } => {
            if server.trim().is_empty() || tool.trim().is_empty() {
                return Err("server and tool are required".to_string());
            }
            let (root, agent) = cli_identity(args)?;
            let arguments = read_call_arguments()?;
            let result = call_tool(root, agent, server, tool, arguments).await?;
            emit_call(args.format, &result)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Ready,
    AuthorizationRequired,
    InsufficientScope,
    Forbidden,
    HttpError,
    Timeout,
    ConnectionFailed,
    MissingEnvironment,
    InitializationFailed,
}

impl CheckStatus {
    fn message(self) -> &'static str {
        match self {
            Self::Ready => "MCP initialization succeeded",
            Self::AuthorizationRequired => {
                "Authorization is required or the supplied credential was rejected"
            }
            Self::InsufficientScope => "The server requires additional OAuth scopes",
            Self::Forbidden => "The server refused access",
            Self::HttpError => "The endpoint returned an unexpected HTTP status",
            Self::Timeout => "MCP initialization timed out",
            Self::ConnectionFailed => "Could not connect to the MCP endpoint",
            Self::MissingEnvironment => "A configured environment variable is missing or empty",
            Self::InitializationFailed => {
                "Could not initialize the endpoint as Streamable HTTP MCP"
            }
        }
    }
}

#[derive(Serialize)]
struct CheckResult {
    status: CheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    auth_schemes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_metadata: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_env: Option<String>,
}

async fn check_http(name: &str, config: &McpHttpConfig, timeout_ms: u64) -> CheckResult {
    let mut result = CheckResult {
        status: CheckStatus::InitializationFailed,
        protocol_version: None,
        http_status: None,
        auth_schemes: Vec::new(),
        scopes: Vec::new(),
        resource_metadata: None,
        missing_env: None,
    };
    result.status = match McpHttpClient::check(name, config, timeout_ms).await {
        Ok(HttpCheck::Ready(version)) => {
            result.protocol_version = Some(version);
            CheckStatus::Ready
        }
        Ok(HttpCheck::Rejected {
            status,
            schemes,
            bearer,
        }) => {
            result.http_status = Some(status.as_u16());
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                result.auth_schemes = schemes;
                let mut insufficient_scope = false;
                if let Some(challenge) = bearer {
                    result.scopes = challenge
                        .scope
                        .as_deref()
                        .unwrap_or_default()
                        .split_ascii_whitespace()
                        .map(str::to_string)
                        .collect();
                    result.resource_metadata = challenge
                        .resource_metadata
                        .as_deref()
                        .and_then(|raw| reqwest::Url::parse(raw).ok())
                        .filter(|url| matches!(url.scheme(), "http" | "https"))
                        .map(|mut url| {
                            let _ = url.set_password(None);
                            let _ = url.set_username("");
                            url.set_query(None);
                            url.set_fragment(None);
                            url.to_string()
                        });
                    insufficient_scope = challenge.error.as_deref() == Some("insufficient_scope");
                }
                if insufficient_scope {
                    CheckStatus::InsufficientScope
                } else if status == reqwest::StatusCode::UNAUTHORIZED {
                    CheckStatus::AuthorizationRequired
                } else {
                    CheckStatus::Forbidden
                }
            } else {
                CheckStatus::HttpError
            }
        }
        Err(McpError::Timeout { .. }) => CheckStatus::Timeout,
        Err(McpError::Http { source, .. }) if source.is_timeout() => CheckStatus::Timeout,
        Err(McpError::Http { source, .. }) if source.is_connect() => CheckStatus::ConnectionFailed,
        Err(McpError::MissingEnvironment { variable, .. }) => {
            result.missing_env = Some(variable);
            CheckStatus::MissingEnvironment
        }
        Err(_) => CheckStatus::InitializationFailed,
    };
    result
}

fn emit_check(format: ConfigFormat, result: &CheckResult) -> Result<(), String> {
    match format {
        ConfigFormat::Json => crate::commands::print_json(result).map_err(|err| err.to_string()),
        ConfigFormat::Text => {
            println!("{}", result.status.message());
            if let Some(version) = &result.protocol_version {
                println!("Protocol version {version}");
            }
            if let Some(status) = result.http_status {
                println!("HTTP {status}");
            }
            if !result.auth_schemes.is_empty() {
                println!("Authorization schemes {}", result.auth_schemes.join(", "));
            }
            if !result.scopes.is_empty() {
                println!("Scopes {}", result.scopes.join(" "));
            }
            if let Some(url) = &result.resource_metadata {
                println!("Resource metadata {url}");
            }
            if let Some(name) = &result.missing_env {
                println!("Environment variable {name}");
            }
            Ok(())
        }
    }
}

fn read_call_arguments() -> Result<Value, String> {
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .map_err(|err| err.to_string())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(trimmed).map_err(|err| format!("invalid tool arguments JSON: {err}"))
}

fn emit_discover(format: ConfigFormat, result: &McpDiscoverResult) -> Result<(), String> {
    match format {
        ConfigFormat::Json => crate::commands::print_json(result).map_err(|err| err.to_string()),
        ConfigFormat::Text => {
            for server in &result.servers {
                if let Some(error) = &server.error {
                    println!("{} error: {error}", server.name);
                    continue;
                }
                if server.tools.is_empty() {
                    println!("{} (no tools)", server.name);
                }
                for tool in &server.tools {
                    println!("{}.{}", server.name, tool.name);
                }
            }
            Ok(())
        }
    }
}

fn emit_call(format: ConfigFormat, result: &McpCallResult) -> Result<(), String> {
    match format {
        ConfigFormat::Json => crate::commands::print_json(result).map_err(|err| err.to_string()),
        ConfigFormat::Text => {
            println!("{}.{}", result.server, result.tool);
            println!(
                "{}",
                serde_json::to_string_pretty(&result.result).unwrap_or_else(|_| "{}".to_string())
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::InitArgs;
    use crate::commands::init;

    #[tokio::test]
    async fn discover_with_no_mcp_servers_is_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        init::run(&InitArgs {
            agent_id: "demo".to_string(),
            project_root: tmp.path().to_path_buf(),
            force: true,
            interactive: false,
        })
        .expect("init");
        let result = discover(tmp.path(), "demo", None).await.expect("discover");
        assert!(result.servers.is_empty());
    }
}
