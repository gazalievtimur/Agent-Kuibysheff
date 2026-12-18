//! `config mcp` list/get/add/set/remove/tools.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::cli::{ConfigArgs, McpCmd, McpConnectionArgs};
use crate::config::{McpHttpConfig, McpServerConfig, McpStdioConfig, McpTransport};
use crate::mcp::stdio_client::{McpIsolationContext, McpRegistry};
use crate::tool_api::ToolExecutor;

use super::common::{load_profile, parse_kv_pairs, save_profile_config};
use super::{emit_ok, ConfigCmdError};

#[derive(Debug, Serialize)]
struct McpList {
    servers: Vec<McpServerView>,
}

#[derive(Debug, Serialize)]
struct McpServerView {
    name: String,
    transport: String,
    timeout_ms: u64,
    command: Option<String>,
    args: Option<Vec<String>>,
    url: Option<String>,
    cwd: Option<String>,
    required: bool,
    env_keys: BTreeSet<String>,
    header_names: BTreeSet<String>,
    oauth: bool,
}

#[derive(Debug, Serialize)]
struct McpToolsView {
    tools: Vec<String>,
}

pub fn run(args: &ConfigArgs, cmd: &McpCmd) -> Result<(), ConfigCmdError> {
    match cmd {
        McpCmd::List => {
            let profile = load_profile(&args.identity)?;
            let servers = profile
                .config
                .mcp
                .iter()
                .map(server_view)
                .collect::<Vec<_>>();
            emit_ok(args.format, "mcp", "list", &McpList { servers })
        }
        McpCmd::Get { name } => {
            let profile = load_profile(&args.identity)?;
            let server = profile
                .config
                .mcp
                .iter()
                .find(|s| s.name == *name)
                .ok_or_else(|| ConfigCmdError::message(format!("MCP server `{name}` not found")))?;
            emit_ok(args.format, "mcp", "get", &server_view(server))
        }
        McpCmd::Add { name, connection } => {
            let mut profile = load_profile(&args.identity)?;
            if profile.config.mcp.iter().any(|s| s.name == *name) {
                return Err(ConfigCmdError::message(format!(
                    "MCP server `{name}` already exists"
                )));
            }
            let server = edit_server(name, None, connection, &[], &[], false)?;
            let view = server_view(&server);
            profile.config.mcp.push(server);
            save_profile_config(&profile.paths, &profile.config)?;
            emit_ok(args.format, "mcp", "add", &view)
        }
        McpCmd::Set {
            name,
            connection,
            remove_header,
            remove_env,
            clear_oauth,
        } => {
            let mut profile = load_profile(&args.identity)?;
            let idx = profile
                .config
                .mcp
                .iter()
                .position(|s| s.name == *name)
                .ok_or_else(|| ConfigCmdError::message(format!("MCP server `{name}` not found")))?;
            let updated = edit_server(
                name,
                Some(&profile.config.mcp[idx]),
                connection,
                remove_header,
                remove_env,
                *clear_oauth,
            )?;
            profile.config.mcp[idx] = updated;
            save_profile_config(&profile.paths, &profile.config)?;
            emit_ok(
                args.format,
                "mcp",
                "set",
                &server_view(&profile.config.mcp[idx]),
            )
        }
        McpCmd::Remove { name } => {
            let mut profile = load_profile(&args.identity)?;
            let before = profile.config.mcp.len();
            profile.config.mcp.retain(|s| s.name != *name);
            if profile.config.mcp.len() == before {
                return Err(ConfigCmdError::message(format!(
                    "MCP server `{name}` not found"
                )));
            }
            save_profile_config(&profile.paths, &profile.config)?;
            emit_ok(
                args.format,
                "mcp",
                "remove",
                &serde_json::json!({ "name": name }),
            )
        }
        McpCmd::Tools { server } => {
            let profile = load_profile(&args.identity)?;
            let configs: Vec<_> = if let Some(name) = server {
                let one = profile
                    .config
                    .mcp
                    .iter()
                    .find(|s| s.name == *name)
                    .ok_or_else(|| {
                        ConfigCmdError::message(format!("MCP server `{name}` not found"))
                    })?;
                vec![one.clone()]
            } else {
                profile.config.mcp.clone()
            };
            if configs.is_empty() {
                return emit_ok(args.format, "mcp", "tools", &McpToolsView { tools: vec![] });
            }
            let tools = connect_and_list(
                &configs,
                &profile.paths.project_root,
                &profile.paths.agent_id,
            )?;
            emit_ok(args.format, "mcp", "tools", &McpToolsView { tools })
        }
    }
}

fn edit_server(
    name: &str,
    existing: Option<&McpServerConfig>,
    args: &McpConnectionArgs,
    remove_header: &[String],
    remove_env: &[String],
    clear_oauth: bool,
) -> Result<McpServerConfig, ConfigCmdError> {
    let previous = existing.map(|server| &server.transport);
    let mut transport = match (&args.command, &args.url, previous) {
        (Some(command), None, Some(McpTransport::Stdio(config))) if !command.trim().is_empty() => {
            let mut config = config.clone();
            config.command.clone_from(command);
            McpTransport::Stdio(config)
        }
        (Some(command), None, _) if !command.trim().is_empty() => {
            McpTransport::Stdio(McpStdioConfig {
                command: command.clone(),
                args: Vec::new(),
                env: HashMap::new(),
                env_from: HashMap::new(),
                cwd: None,
            })
        }
        (None, Some(url), Some(McpTransport::Http(config))) if !url.trim().is_empty() => {
            let mut config = config.clone();
            config.set_url(url).map_err(ConfigCmdError::message)?;
            McpTransport::Http(config)
        }
        (None, Some(url), _) if !url.trim().is_empty() => McpTransport::Http(McpHttpConfig {
            url: url.clone(),
            headers: HashMap::new(),
            header_env: HashMap::new(),
            bearer_token_env: None,
            auth: None,
        }),
        (None, None, Some(transport)) => transport.clone(),
        _ => {
            return Err(ConfigCmdError::message(
                "specify one of `--command` or `--url`",
            ))
        }
    };

    let oauth_requested = args.oauth
        || args.oauth_client_id.is_some()
        || args.oauth_client_metadata_url.is_some()
        || args.oauth_client_secret_env.is_some()
        || !args.oauth_scope.is_empty()
        || args.oauth_redirect_port.is_some()
        || args.oauth_token_store.is_some();
    match &mut transport {
        McpTransport::Stdio(config) => {
            if !args.headers.is_empty()
                || !args.header_env.is_empty()
                || args.bearer_token_env.is_some()
                || !remove_header.is_empty()
                || oauth_requested
                || clear_oauth
            {
                return Err(ConfigCmdError::message(
                    "HTTP header and OAuth options require an HTTP MCP server",
                ));
            }
            if !args.args.is_empty() {
                config.args.clone_from(&args.args);
            }
            if args.cwd.is_some() {
                config.cwd.clone_from(&args.cwd);
            }
            for key in remove_env {
                config.env.remove(key);
                config.env_from.remove(key);
            }
            for (key, value) in parse_kv_pairs(&args.env)? {
                config.env_from.remove(key);
                config.env.insert(key.to_string(), value.to_string());
            }
            for (key, variable) in parse_kv_pairs(&args.env_from)? {
                validate_variable(key)?;
                validate_variable(variable)?;
                config.env.remove(key);
                config
                    .env_from
                    .insert(key.to_string(), variable.to_string());
            }
        }
        McpTransport::Http(config) => {
            if !args.args.is_empty()
                || !args.env.is_empty()
                || !args.env_from.is_empty()
                || args.cwd.is_some()
                || !remove_env.is_empty()
            {
                return Err(ConfigCmdError::message(
                    "stdio options require a stdio MCP server",
                ));
            }
            if clear_oauth && oauth_requested {
                return Err(ConfigCmdError::message(
                    "`--clear-oauth` conflicts with OAuth options",
                ));
            }
            for header in remove_header {
                remove_http_header(config, header);
            }
            for (header, value) in parse_kv_pairs(&args.headers)? {
                validate_header_name(header)?;
                reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| ConfigCmdError::message("invalid HTTP header value"))?;
                remove_http_header(config, header);
                config.headers.insert(header.to_string(), value.to_string());
            }
            for (header, variable) in parse_kv_pairs(&args.header_env)? {
                validate_header_name(header)?;
                validate_variable(variable)?;
                remove_http_header(config, header);
                config
                    .header_env
                    .insert(header.to_string(), variable.to_string());
            }
            if let Some(variable) = &args.bearer_token_env {
                validate_variable(variable)?;
                remove_http_header(config, "authorization");
                config.bearer_token_env = Some(variable.clone());
            }
            if clear_oauth {
                config.auth = None;
            }
            if oauth_requested {
                let auth = config.auth.get_or_insert_with(Default::default);
                if let Some(id) = &args.oauth_client_id {
                    auth.client_id = Some(id.clone());
                    auth.client_id_metadata_url = None;
                }
                if let Some(url) = &args.oauth_client_metadata_url {
                    auth.client_id_metadata_url = Some(url.clone());
                    auth.client_id = None;
                }
                if let Some(variable) = &args.oauth_client_secret_env {
                    validate_variable(variable)?;
                    auth.client_secret_env = Some(variable.clone());
                }
                if !args.oauth_scope.is_empty() {
                    auth.scopes.clone_from(&args.oauth_scope);
                }
                if let Some(port) = args.oauth_redirect_port {
                    auth.redirect_port = port;
                }
                if args.oauth_token_store.is_some() {
                    auth.token_store.clone_from(&args.oauth_token_store);
                }
            }
            if (oauth_requested
                || args.bearer_token_env.is_some()
                || !args.headers.is_empty()
                || !args.header_env.is_empty())
                && config.auth.is_some()
                && (config.bearer_token_env.is_some()
                    || config
                        .headers
                        .keys()
                        .chain(config.header_env.keys())
                        .any(|name| name.eq_ignore_ascii_case("authorization")))
            {
                return Err(ConfigCmdError::message(
                    "choose OAuth or an Authorization header",
                ));
            }
        }
    }

    Ok(McpServerConfig {
        name: name.to_string(),
        timeout_ms: args
            .timeout_ms
            .or(existing.map(|server| server.timeout_ms))
            .unwrap_or_else(McpServerConfig::default_timeout_ms),
        required: existing.is_none_or(|server| server.required),
        transport,
    })
}

fn validate_variable(variable: &str) -> Result<(), ConfigCmdError> {
    let mut name = variable.bytes();
    if name
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && name.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Ok(());
    }
    Err(ConfigCmdError::message(
        "expected an environment variable name",
    ))
}

fn validate_header_name(name: &str) -> Result<(), ConfigCmdError> {
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map(|_| ())
        .map_err(|_| ConfigCmdError::message("invalid HTTP header name"))
}

fn remove_http_header(config: &mut McpHttpConfig, header: &str) {
    config
        .headers
        .retain(|name, _| !name.eq_ignore_ascii_case(header));
    config
        .header_env
        .retain(|name, _| !name.eq_ignore_ascii_case(header));
    if header.eq_ignore_ascii_case("authorization") {
        config.bearer_token_env = None;
    }
}

fn server_view(server: &McpServerConfig) -> McpServerView {
    match &server.transport {
        McpTransport::Stdio(stdio) => McpServerView {
            name: server.name.clone(),
            transport: "stdio".to_string(),
            timeout_ms: server.timeout_ms,
            command: Some(stdio.command.clone()),
            args: Some(stdio.args.clone()),
            url: None,
            cwd: stdio.cwd.as_ref().map(|p| p.display().to_string()),
            required: server.required,
            env_keys: stdio
                .env
                .keys()
                .chain(stdio.env_from.keys())
                .cloned()
                .collect(),
            header_names: BTreeSet::new(),
            oauth: false,
        },
        McpTransport::Http(http) => McpServerView {
            name: server.name.clone(),
            transport: "http".to_string(),
            timeout_ms: server.timeout_ms,
            command: None,
            args: None,
            url: Some(http.url.clone()),
            cwd: None,
            required: server.required,
            env_keys: BTreeSet::new(),
            header_names: http
                .headers
                .keys()
                .chain(http.header_env.keys())
                .map(|name| name.to_ascii_lowercase())
                .chain(
                    http.bearer_token_env
                        .iter()
                        .map(|_| "authorization".to_string()),
                )
                .collect(),
            oauth: http.auth.is_some(),
        },
    }
}

fn connect_and_list(
    configs: &[McpServerConfig],
    project_root: &std::path::Path,
    agent_id: &str,
) -> Result<Vec<String>, ConfigCmdError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(ConfigCmdError::from)?;
    runtime.block_on(async {
        let isolation = McpIsolationContext {
            project_root: Some(project_root.to_path_buf()),
            agent_id: agent_id.to_string(),
        };
        let registry =
            McpRegistry::connect_all_isolated(configs, None, CancellationToken::new(), isolation)
                .await
                .map_err(|err| ConfigCmdError::message(err.to_string()))?;
        let tools = registry.available_tools();
        registry.shutdown().await;
        Ok(tools)
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::cli::{AgentIdentityArgs, ConfigArgs, ConfigFormat, InitArgs, McpCmd};
    use crate::commands::init;
    use crate::config::load_config;
    use crate::project_paths::resolve_agent_identity;

    use super::{edit_server, run, server_view};

    const SECRET: &str = "mcp-test-secret-value-7f3a";

    fn config_args(root: &Path, agent_id: &str) -> ConfigArgs {
        ConfigArgs {
            identity: AgentIdentityArgs {
                project_root: root.to_path_buf(),
                agent: agent_id.to_string(),
            },
            format: ConfigFormat::Json,
            command: crate::cli::ConfigCommand::Show,
        }
    }

    fn init_agent(root: &tempfile::TempDir, agent_id: &str) {
        init::run(&InitArgs {
            agent_id: agent_id.to_string(),
            project_root: root.path().to_path_buf(),
            force: false,
            interactive: false,
        })
        .expect("init");
    }

    #[test]
    fn mcp_add_persists_and_emitted_view_omits_stdio_env_secret() {
        let root = tempfile::tempdir().expect("temp");
        let agent_id = "mcp-add-stdio";
        init_agent(&root, agent_id);
        let args = config_args(root.path(), agent_id);

        run(
            &args,
            &McpCmd::Add {
                name: "demo".to_string(),
                connection: Box::new(crate::cli::McpConnectionArgs {
                    command: Some("echo".to_string()),
                    args: vec!["hi".to_string()],
                    env: vec![format!("TOKEN={SECRET}")],
                    ..Default::default()
                }),
            },
        )
        .expect("add");

        let paths = resolve_agent_identity(root.path(), agent_id, None).expect("paths");
        let (cfg, _) = load_config(&paths.config).expect("config");
        let saved = cfg
            .mcp
            .iter()
            .find(|s| s.name == "demo")
            .expect("saved server");
        match &saved.transport {
            crate::config::McpTransport::Stdio(stdio) => {
                assert_eq!(stdio.env.get("TOKEN").map(String::as_str), Some(SECRET));
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }

        let json = serde_json::to_string(&server_view(saved)).expect("view json");
        assert!(
            !json.contains(SECRET),
            "user-facing view must not expose env secrets: {json}"
        );
    }

    #[test]
    fn mcp_add_emitted_view_omits_http_header_secret() {
        let root = tempfile::tempdir().expect("temp");
        let agent_id = "mcp-add-http";
        init_agent(&root, agent_id);
        let args = config_args(root.path(), agent_id);

        run(
            &args,
            &McpCmd::Add {
                name: "remote".to_string(),
                connection: Box::new(crate::cli::McpConnectionArgs {
                    url: Some("https://example.test/mcp".to_string()),
                    headers: vec![format!("Authorization=Bearer {SECRET}")],
                    ..Default::default()
                }),
            },
        )
        .expect("add");

        let paths = resolve_agent_identity(root.path(), agent_id, None).expect("paths");
        let (cfg, _) = load_config(&paths.config).expect("config");
        let saved = cfg
            .mcp
            .iter()
            .find(|s| s.name == "remote")
            .expect("saved server");
        let json = serde_json::to_string(&server_view(saved)).expect("view json");
        assert!(
            !json.contains(SECRET),
            "user-facing view must not expose header secrets: {json}"
        );
    }

    #[test]
    fn mcp_add_rejects_duplicate_name() {
        let root = tempfile::tempdir().expect("temp");
        let agent_id = "mcp-dup";
        init_agent(&root, agent_id);
        let args = config_args(root.path(), agent_id);
        let add = McpCmd::Add {
            name: "dup".to_string(),
            connection: Box::new(crate::cli::McpConnectionArgs {
                command: Some("echo".to_string()),
                ..Default::default()
            }),
        };
        run(&args, &add).expect("first add");
        let err = run(&args, &add).expect_err("duplicate");
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    #[test]
    fn mcp_remove_deletes_saved_server() {
        let root = tempfile::tempdir().expect("temp");
        let agent_id = "mcp-rm";
        init_agent(&root, agent_id);
        let args = config_args(root.path(), agent_id);
        run(
            &args,
            &McpCmd::Add {
                name: "gone".to_string(),
                connection: Box::new(crate::cli::McpConnectionArgs {
                    command: Some("echo".to_string()),
                    ..Default::default()
                }),
            },
        )
        .expect("add");
        run(
            &args,
            &McpCmd::Remove {
                name: "gone".to_string(),
            },
        )
        .expect("remove");

        let paths = resolve_agent_identity(root.path(), agent_id, None).expect("paths");
        let (cfg, _) = load_config(&paths.config).expect("config");
        assert!(!cfg.mcp.iter().any(|s| s.name == "gone"));
    }

    #[test]
    fn editing_stdio_environment_sources_preserves_other_settings() {
        let initial = edit_server(
            "local",
            None,
            &crate::cli::McpConnectionArgs {
                command: Some("server".into()),
                env: vec!["TOKEN=old".into()],
                ..Default::default()
            },
            &[],
            &[],
            false,
        )
        .expect("stdio server");
        let updated = edit_server(
            "local",
            Some(&initial),
            &crate::cli::McpConnectionArgs {
                env_from: vec!["TOKEN=MCP_TOKEN".into()],
                args: vec!["--readonly".into()],
                ..Default::default()
            },
            &[],
            &[],
            false,
        )
        .expect("replace literal with environment reference");
        let crate::config::McpTransport::Stdio(stdio) = updated.transport else {
            panic!("expected stdio");
        };
        assert_eq!(stdio.command, "server");
        assert_eq!(stdio.args, ["--readonly"]);
        assert!(stdio.env.is_empty());
        assert_eq!(
            stdio.env_from.get("TOKEN").map(String::as_str),
            Some("MCP_TOKEN")
        );
    }

    #[test]
    fn editing_http_authentication_replaces_and_removes_credentials() {
        let initial = edit_server(
            "remote",
            None,
            &crate::cli::McpConnectionArgs {
                url: Some("https://example.test/mcp".into()),
                header_env: vec!["X-API-Key=MCP_KEY".into()],
                ..Default::default()
            },
            &[],
            &[],
            false,
        )
        .expect("HTTP server");
        let bearer = edit_server(
            "remote",
            Some(&initial),
            &crate::cli::McpConnectionArgs {
                bearer_token_env: Some("MCP_TOKEN".into()),
                ..Default::default()
            },
            &["X-API-Key".into()],
            &[],
            false,
        )
        .expect("bearer credentials");
        let crate::config::McpTransport::Http(http) = &bearer.transport else {
            panic!("expected HTTP");
        };
        assert!(http.header_env.is_empty());
        assert_eq!(http.bearer_token_env.as_deref(), Some("MCP_TOKEN"));

        let oauth = edit_server(
            "remote",
            Some(&bearer),
            &crate::cli::McpConnectionArgs {
                oauth_client_id: Some("client".into()),
                oauth_scope: vec!["tools:read".into()],
                ..Default::default()
            },
            &["Authorization".into()],
            &[],
            false,
        )
        .expect("OAuth credentials");
        let crate::config::McpTransport::Http(http) = oauth.transport else {
            panic!("expected HTTP");
        };
        assert!(http.bearer_token_env.is_none());
        let auth = http.auth.expect("OAuth settings");
        assert_eq!(auth.client_id.as_deref(), Some("client"));
        assert_eq!(auth.scopes, ["tools:read"]);
    }
}
