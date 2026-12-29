//! `config tools effective` — access ∩ skills [∩ discovered MCP].

use std::collections::{BTreeSet, HashSet};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::access::known_builtins;
use crate::cli::{ConfigArgs, ToolsCmd};
use crate::mcp::stdio_client::{McpIsolationContext, McpRegistry};
use crate::tool_api::ToolExecutor;
use crate::tools::registry;

use super::common::{load_profile, parse_skills};
use super::{emit_ok, ConfigCmdError};

#[derive(Debug, Serialize)]
struct EffectiveTools {
    effective: Vec<String>,
    builtins: Vec<String>,
    skill_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    configured_not_probed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovered_mcp: Option<Vec<String>>,
    connected: bool,
}

pub fn run(args: &ConfigArgs, cmd: &ToolsCmd) -> Result<(), ConfigCmdError> {
    match cmd {
        ToolsCmd::Effective { connect } => {
            let profile = load_profile(&args.identity)?;
            let data = effective_tools(&profile, *connect)?;
            emit_ok(args.format, "tools", "effective", &data)
        }
    }
}

fn effective_tools(
    profile: &super::common::LoadedProfile,
    connect: bool,
) -> Result<EffectiveTools, ConfigCmdError> {
    let catalog = parse_skills(&profile.settings)?;
    let skill_tools: BTreeSet<String> = catalog
        .allowed_tool_set()
        .into_iter()
        .map(|name| registry::canonical_builtin_name(&name).to_string())
        .collect();

    let access_builtins: BTreeSet<String> = profile
        .access
        .allowed_builtins()
        .iter()
        .map(|t| registry::canonical_builtin_name(&t.qualified()).to_string())
        .collect();

    let builtin_names: HashSet<&str> = known_builtins().collect();
    let mut effective_builtins: Vec<String> = skill_tools
        .iter()
        .filter(|t| builtin_names.contains(t.as_str()) && access_builtins.contains(*t))
        .cloned()
        .collect();
    effective_builtins.sort();

    let mcp_from_skills: Vec<String> = skill_tools
        .iter()
        .filter(|t| !builtin_names.contains(t.as_str()))
        .cloned()
        .collect();

    let (effective_mcp, configured_not_probed, discovered) = if connect {
        let discovered = if profile.config.mcp.is_empty() {
            Vec::new()
        } else {
            connect_discovered(
                &profile.config.mcp,
                &profile.paths.project_root,
                &profile.paths.agent_id,
            )?
        };
        let discovered_set: HashSet<_> = discovered.iter().cloned().collect();
        let mut effective: Vec<String> = mcp_from_skills
            .iter()
            .filter(|t| discovered_set.contains(*t))
            .cloned()
            .collect();
        effective.sort();
        (effective, Vec::new(), Some(discovered))
    } else {
        let mut not_probed = mcp_from_skills;
        not_probed.sort();
        (Vec::new(), not_probed, None)
    };

    let mut effective = effective_builtins.clone();
    effective.extend(effective_mcp);
    if !profile.settings.skill_packages.is_empty() {
        effective.push("profile.list_skill".to_string());
        effective.push("profile.read_skill".to_string());
        effective_builtins.push("profile.list_skill".to_string());
        effective_builtins.push("profile.read_skill".to_string());
    }
    for name in ["agent.list_tools", "agent.describe_tool", "agent.guide"] {
        effective.push(name.to_string());
        effective_builtins.push(name.to_string());
    }
    effective.sort();
    effective.dedup();
    effective_builtins.sort();
    effective_builtins.dedup();

    Ok(EffectiveTools {
        effective,
        builtins: effective_builtins,
        skill_tools: skill_tools.into_iter().collect(),
        configured_not_probed,
        discovered_mcp: discovered,
        connected: connect,
    })
}

fn connect_discovered(
    configs: &[crate::config::McpServerConfig],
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
    use super::*;
    use crate::cli::{AgentIdentityArgs, ConfigArgs, ConfigCommand, ConfigFormat, InitArgs};
    use crate::commands::init;
    use crate::project_paths::resolve_agent_identity;
    use crate::skills::package::write_body;

    #[test]
    fn effective_tools_include_profile_readers_when_a_skill_folder_exists() {
        let root = tempfile::tempdir().expect("temp");
        let agent_id = "tools-demo";
        init::run(&InitArgs {
            agent_id: agent_id.to_string(),
            project_root: root.path().to_path_buf(),
            force: false,
            interactive: false,
        })
        .expect("init");
        let paths = resolve_agent_identity(root.path(), agent_id, None).expect("paths");
        write_body(&paths.settings_dir, "workspace", "# Steps\n").expect("body");
        let args = ConfigArgs {
            identity: AgentIdentityArgs {
                project_root: root.path().to_path_buf(),
                agent: agent_id.to_string(),
            },
            format: ConfigFormat::Json,
            command: ConfigCommand::Show,
        };
        let profile = load_profile(&args.identity).expect("profile");
        let data = effective_tools(&profile, false).expect("effective");
        assert!(
            data.effective.iter().any(|t| t == "profile.read_skill"),
            "effective: {:?}",
            data.effective
        );
        assert!(
            data.builtins.iter().any(|t| t == "profile.read_skill"),
            "builtins: {:?}",
            data.builtins
        );
    }
}
