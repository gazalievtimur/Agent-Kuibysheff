use std::path::Path;

use crate::access::{EffectiveToolPolicy, ResolvedAccessPolicy};
use crate::tools::registry::{self, BuiltinPrompt, BUILTINS};

/// How the model loads tool names, descriptions, and argument schemas.
///
/// Present on every model request: the system message and the initial user goal.
pub const AGENT_AS_MCP_BLOCK: &str = "\
Agent As MCP:
Tool names in this prompt are not a contract. Before the first call to any other tool, call server \"agent\", tool \"list_tools\", arguments {}. The result lists every tool this run may call, with server, name, and description. For one tool's argument schema call server \"agent\", tool \"describe_tool\", arguments {\"server\":\"<server>\",\"tool\":\"<tool>\"}. Both return only allowed tools.";

/// Shown on every run. Points at `agent.guide` without embedding the manual.
pub const AGENT_CONFIG_BLOCK: &str = "\
Agent configuration:
- If the user asks to configure an agent, call server \"agent\", tool \"guide\", arguments {} before changing a profile.
- Saved profile edits apply on the next start. This process does not reload access, MCP, or the prompt.
- config.* tools are callable only when list_tools includes them.";

/// Builds the dynamic runtime rules section of the system prompt.
///
/// Only tools that are actually in the effective allowlist are described, so the
/// model is not encouraged to call tools that would be denied at runtime.
pub fn build_runtime_rules(
    effective: &EffectiveToolPolicy,
    access: &ResolvedAccessPolicy,
    home: &Path,
    workspace: &Path,
) -> String {
    let mut lines = vec![
        "Runtime rules:".to_string(),
        "- Stay within configured limits.".to_string(),
        format!(
            "- The home directory is `{home}`. All file writes must use home.write and paths relative to this directory.",
            home = home.display()
        ),
        "- Input files are read-only context and are not copied into home automatically."
            .to_string(),
    ];

    let mut builtins = Vec::new();
    let mut home_run_allowed = false;
    for descriptor in BUILTINS {
        if !effective.allows_server_tool(descriptor.server, descriptor.tool) {
            continue;
        }
        if descriptor.requires_programs && access.programs().is_empty() {
            continue;
        }
        if let Some(line) = prompt_line_for(descriptor, access, workspace) {
            if descriptor.server == "home" && descriptor.tool == "run" {
                home_run_allowed = true;
            }
            builtins.push(line);
        }
    }

    let home_read_allowed = effective.allows_server_tool("home", "list")
        || effective.allows_server_tool("home", "read");
    let workspace_allowed = effective.allows_server_tool("local_tools", "search_docs")
        || effective.allows_server_tool("local_tools", "read_file");
    let mcp_tools: Vec<String> = effective
        .tools()
        .iter()
        .filter(|t| !registry::is_builtin_server(t.server()))
        .map(|t| format!("- {}.{}", t.server(), t.tool()))
        .collect();

    if workspace_allowed {
        lines.push(format!(
            "- The workspace directory is `{workspace}`.",
            workspace = workspace.display()
        ));
    }
    if let Some(roots) =
        file_roots_line(home_read_allowed, workspace_allowed, !mcp_tools.is_empty())
    {
        lines.push(roots);
    }

    if !builtins.is_empty() {
        lines.push("Available built-in tools:".to_string());
        lines.extend(builtins);
    }

    if home_run_allowed {
        append_home_run_sandbox_contract(&mut lines, access);
    }

    if !mcp_tools.is_empty() {
        lines.push("Available MCP tools:".to_string());
        lines.extend(mcp_tools);
    }

    if effective.allows_server_tool("home", "write") {
        lines.push("- For coding tasks, write deliverables under out/ and create out/manifest.json according to the orchestrator contract in the supplied rules.".to_string());
        lines.push("- One home.write per turn.".to_string());
    }

    lines.push("- When the goal is achieved, return done=true and fill `result`.".to_string());
    lines.push("- Return strict JSON and never use markdown.".to_string());
    lines.push(String::new());
    lines.push(AGENT_AS_MCP_BLOCK.to_string());
    lines.push(String::new());
    lines.push(AGENT_CONFIG_BLOCK.to_string());

    lines.join("\n")
}

/// Injects the shared `home.run` sandbox contract for every entry point.
fn append_home_run_sandbox_contract(lines: &mut Vec<String>, access: &ResolvedAccessPolicy) {
    lines.push("home.run sandbox contract:".to_string());
    lines.push(
        "- home.run may use the network; only the listed program aliases may be used.".to_string(),
    );
    for (alias, program) in access.programs() {
        let executable = program.executable.as_path().display();
        if program.runtime_read_roots.is_empty() {
            lines.push(format!("- program `{alias}` executable `{executable}`"));
        } else {
            let roots: Vec<String> = program
                .runtime_read_roots
                .iter()
                .map(|root| root.as_path().display().to_string())
                .collect();
            lines.push(format!(
                "- program `{alias}` executable `{executable}`; runtime_read_roots: {}",
                roots.join(", ")
            ));
        }
    }
    lines.push(
        "- The program may read and execute its install tree and runtime_read_roots. It may read home read grants and write home write grants. The user profile, SSH keys, and global git config are unreachable."
            .to_string(),
    );
    lines.push(
        "- On tool error containing `sandbox failure` or `sandbox unavailable`: do not retry the same call; prefer an MCP tool for the same job if available, else stop and record."
            .to_string(),
    );
}

fn file_roots_line(home_read: bool, workspace: bool, mcp: bool) -> Option<String> {
    let mut parts = Vec::new();
    if home_read {
        parts.push("home files are read from the home directory");
    }
    if workspace {
        parts.push("local_tools reads the workspace directory");
    }
    if mcp {
        parts.push("an MCP tool searches only the corpus of its own server");
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("- {}.", parts.join(". ")))
    }
}

fn prompt_line_for(
    descriptor: &registry::ToolDescriptor,
    access: &ResolvedAccessPolicy,
    workspace: &Path,
) -> Option<String> {
    match descriptor.prompt {
        BuiltinPrompt::StaticArgs(args) => Some(format!("- {} {args}", descriptor.name)),
        BuiltinPrompt::HomeRun => {
            let aliases: Vec<&str> = access.programs().keys().map(|a| a.as_str()).collect();
            let example = aliases.first().copied().unwrap_or("python");
            let programs = aliases.join(", ");
            Some(format!(
                "- {} {{\"program\":\"{example}\",\"args\":[\"solution.py\"],\"timeout_ms\":30000}} (available programs: {programs})",
                descriptor.name
            ))
        }
        BuiltinPrompt::HomeWrite => Some(
            "- home.write {\"path\":\"out/file.md\",\"content\":\"file text\"}".to_string(),
        ),
        BuiltinPrompt::HomeRead => Some(format!(
            "- {} {{\"path\":\"relative/path\",\"offset\":0,\"max_chars\":50000}}. Reads a character window from the agent home directory. If truncated, continue with next_offset.",
            descriptor.name
        )),
        BuiltinPrompt::WorkspaceReadFile => Some(format!(
            "- {} {{\"path\":\"relative/path\",\"offset\":0,\"max_chars\":6000}}. Reads a character window from the workspace root (`{workspace}`), not from home. If truncated, continue with next_offset.",
            descriptor.name,
            workspace = workspace.display()
        )),
        BuiltinPrompt::WorkspaceSearchDocs => Some(format!(
            "- {} {{\"query\":\"phrase\",\"max_results\":8}}. Case-insensitive substring search under the workspace root (`{workspace}`). Home files are read with home.list and home.read.",
            descriptor.name,
            workspace = workspace.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;
    use crate::access::config::{
        AccessPolicyConfig, FilesystemPolicyConfig, HomeFsPolicyConfig, ProgramPolicyConfig,
        RunPolicyConfig, ToolsPolicyConfig,
    };
    use crate::access::{AccessResolveInput, QualifiedTool, ResolvedAccessPolicy};
    use crate::tools::registry;

    fn home_read_policy() -> EffectiveToolPolicy {
        let access = ResolvedAccessPolicy::legacy();
        let skills = BTreeSet::from([QualifiedTool::parse("home.read").unwrap()]);
        EffectiveToolPolicy::compile(&access, &skills, [])
    }

    fn all_builtins_policy() -> EffectiveToolPolicy {
        let access = ResolvedAccessPolicy::legacy();
        let skills = BTreeSet::from([
            QualifiedTool::parse("home.list").unwrap(),
            QualifiedTool::parse("home.read").unwrap(),
            QualifiedTool::parse("home.write").unwrap(),
            QualifiedTool::parse("local_tools.search_docs").unwrap(),
            QualifiedTool::parse("local_tools.read_file").unwrap(),
        ]);
        EffectiveToolPolicy::compile(&access, &skills, [])
    }

    fn mcp_policy() -> EffectiveToolPolicy {
        let access = ResolvedAccessPolicy::legacy();
        let skills = BTreeSet::from([
            QualifiedTool::parse("home.read").unwrap(),
            QualifiedTool::parse("docs.search").unwrap(),
        ]);
        let mcp = [QualifiedTool::parse("docs.search").unwrap()];
        EffectiveToolPolicy::compile(&access, &skills, mcp)
    }

    fn home_run_access_and_policy() -> (ResolvedAccessPolicy, EffectiveToolPolicy) {
        let dir = tempdir().expect("tempdir");
        let runtime = dir.path().join("runtime");
        fs::create_dir_all(&runtime).expect("runtime");
        let exe_path = dir.path().join("python-stub");
        {
            let mut file = fs::File::create(&exe_path).expect("create exe");
            writeln!(file, "stub").expect("write");
        }

        let access_cfg = AccessPolicyConfig {
            tools: ToolsPolicyConfig {
                builtins: vec![
                    "home.list".to_string(),
                    "home.read".to_string(),
                    "home.write".to_string(),
                    "home.run".to_string(),
                ],
            },
            filesystem: FilesystemPolicyConfig {
                home: HomeFsPolicyConfig {
                    read: vec!["in".to_string(), "out".to_string()],
                    write: vec!["out".to_string()],
                },
                workspace: None,
                input_roots: Vec::new(),
            },
            run: RunPolicyConfig {
                programs: vec![ProgramPolicyConfig {
                    name: "python".to_string(),
                    executable: PathBuf::from("python-stub"),
                    runtime_read_roots: vec![PathBuf::from("runtime")],
                    inherit_env: Vec::new(),
                    allow_children: false,
                }],
                max_args: 32,
                max_arg_chars: 4096,
                max_output_chars: 200_000,
                max_timeout_ms: 120_000,
                max_processes: 32,
            },
            ..AccessPolicyConfig::default()
        };

        let access = ResolvedAccessPolicy::try_from(AccessResolveInput {
            access: Some(&access_cfg),
            config_dir: dir.path(),
        })
        .expect("resolve");
        // Keep temp paths alive while CanonicalRoot strings are displayed.
        let _kept = dir.keep();

        let skills = BTreeSet::from([
            QualifiedTool::parse("home.list").unwrap(),
            QualifiedTool::parse("home.read").unwrap(),
            QualifiedTool::parse("home.write").unwrap(),
            QualifiedTool::parse("home.run").unwrap(),
        ]);
        let effective = EffectiveToolPolicy::compile(&access, &skills, []);
        (access, effective)
    }

    #[test]
    fn runtime_rules_mention_only_allowed_tools() {
        let rules = build_runtime_rules(
            &home_read_policy(),
            &ResolvedAccessPolicy::legacy(),
            PathBuf::from("/home").as_path(),
            PathBuf::from("/workspace").as_path(),
        );

        assert!(rules.contains("- home.read"));
        assert!(
            rules.contains("If truncated, continue with next_offset."),
            "home.read must teach window pagination: {rules}"
        );
        assert!(!rules.contains("- home.write"));
        assert!(!rules.contains("- home.run"));
        assert!(!rules.contains("local_tools.search_docs"));
        assert!(!rules.contains("local_tools.read_file"));
        assert!(
            rules.contains("home files are read from the home directory"),
            "home-only runs must still name the home root: {rules}"
        );
        assert!(
            !rules.contains("The workspace directory is"),
            "workspace root is named only when local_tools is allowed: {rules}"
        );
        assert!(
            !rules.contains("home.run sandbox contract"),
            "sandbox contract only when home.run is advertised: {rules}"
        );
        assert!(
            rules.contains("Agent As MCP"),
            "Agent As MCP is part of every runtime prompt: {rules}"
        );
        assert!(
            rules.contains("tool \"guide\""),
            "every runtime prompt must point at agent.guide: {rules}"
        );
        assert!(
            rules.contains("next start"),
            "profile edits must be described as next-start: {rules}"
        );
    }

    #[test]
    fn runtime_rules_include_all_allowed_builtins() {
        let rules = build_runtime_rules(
            &all_builtins_policy(),
            &ResolvedAccessPolicy::legacy(),
            PathBuf::from("/home").as_path(),
            PathBuf::from("/workspace").as_path(),
        );

        assert!(rules.contains("home.list"));
        assert!(rules.contains("home.read"));
        assert!(rules.contains("home.write"));
        assert!(
            rules.contains("- home files are read from the home directory. local_tools reads the workspace directory."),
            "allowed home and workspace tools must be named as separate roots: {rules}"
        );
        assert!(
            rules.contains("Agent As MCP"),
            "every runtime prompt must explain Agent As MCP: {rules}"
        );
        assert!(rules.contains("list_tools"));
        assert!(rules.contains("describe_tool"));
        assert!(
            !rules.contains("<<<FILE"),
            "the raw body protocol stays in the tool description: {rules}"
        );
        assert!(!rules.contains("few hundred"), "{rules}");
        assert!(rules.contains("local_tools.search_docs"));
        assert!(rules.contains("local_tools.read_file"));
        assert!(
            rules.contains("The workspace directory is `/workspace`."),
            "runtime rules must name the workspace root: {rules}"
        );
        assert!(
            rules.contains("local_tools reads the workspace directory"),
            "runtime rules must separate home from workspace: {rules}"
        );
        assert!(
            rules.contains(
                "Case-insensitive substring search under the workspace root (`/workspace`)"
            ),
            "search_docs must name the workspace root: {rules}"
        );
        assert!(!rules.contains("home.run"));
    }

    #[test]
    fn runtime_rules_include_mcp_tools() {
        let rules = build_runtime_rules(
            &mcp_policy(),
            &ResolvedAccessPolicy::legacy(),
            PathBuf::from("/home").as_path(),
            PathBuf::from("/workspace").as_path(),
        );

        assert!(rules.contains("Available MCP tools:"));
        assert!(rules.contains("- docs.search"));
        assert!(rules.contains("home.read"));
        assert!(
            rules.contains("an MCP tool searches only the corpus of its own server"),
            "MCP runs must say the server owns its corpus: {rules}"
        );
    }

    #[test]
    fn runtime_rules_include_home_run_sandbox_contract() {
        let (access, effective) = home_run_access_and_policy();
        let rules = build_runtime_rules(
            &effective,
            &access,
            PathBuf::from("/home").as_path(),
            PathBuf::from("/workspace").as_path(),
        );

        assert!(
            rules.contains("- home.run"),
            "home.run must be advertised: {rules}"
        );
        assert!(
            rules.contains("may use the network"),
            "sandbox contract must state network access: {rules}"
        );
        assert!(
            rules.contains("sandbox failure"),
            "sandbox contract must teach no-retry on sandbox failure: {rules}"
        );
        assert!(
            rules.contains("program `python`"),
            "sandbox contract must list program aliases: {rules}"
        );
        assert!(
            rules.contains("runtime_read_roots"),
            "sandbox contract must mention runtime_read_roots: {rules}"
        );
    }

    #[test]
    fn advertised_builtins_match_registry_prompt_coverage() {
        // Every non-requires_programs builtin must be representable in the prompt.
        for descriptor in registry::BUILTINS {
            if descriptor.requires_programs {
                continue;
            }
            match descriptor.prompt {
                BuiltinPrompt::StaticArgs(args) => {
                    assert!(args.starts_with('{'), "static args for {}", descriptor.name);
                }
                BuiltinPrompt::HomeRead
                | BuiltinPrompt::HomeWrite
                | BuiltinPrompt::WorkspaceReadFile
                | BuiltinPrompt::WorkspaceSearchDocs => {}
                BuiltinPrompt::HomeRun => {
                    panic!("home.run should set requires_programs");
                }
            }
        }
    }
}
