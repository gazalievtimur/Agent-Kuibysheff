//! CLI argument parsing with clap subcommands.

mod agent;
mod check;
mod config;
mod init;
mod mcp;
mod ui;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::billing::Money;

/// Where `run` writes live progress events. Stdout stays a single `RunOutput`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ProgressOutput {
    /// No progress events.
    #[default]
    Off,
    /// One NDJSON [`crate::agent::ProgressEvent`] per line on stderr.
    Stderr,
}

pub use agent::{AgentArgs, AgentCommand, AgentOutCommand};
pub use check::CheckArgs;
pub use config::{
    AccessCmd, BillingCmd, BuiltinsCmd, ConfigArgs, ConfigCommand, ConfigFormat, DocumentCmd,
    EventMcpCmd, ImportArgs, LimitsCmd, McpCmd, McpConnectionArgs, PromptCmd, ProviderCmd,
    RulesCmd, SecretCmd, SkillBodyCmd, SkillCmd, SkillFileCmd, SkillToolsCmd, ToolsCmd,
};
pub use init::InitArgs;
pub use mcp::{McpProbeArgs, McpProbeCommand};
pub use ui::UiArgs;

/// Top-level CLI.
#[derive(Debug, Parser)]
#[command(
    name = "kbshff",
    version,
    about = "kbshff CLI worker and agent tooling"
)]
pub struct Cli {
    /// When omitted (and stdin/stdout are a TTY), runs the interactive setup wizard.
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run one worker iteration (orchestrator entrypoint).
    Run(RunArgs),
    /// Serve Agent Client Protocol (ACP) over stdio for IDE hosts.
    Acp(AcpArgs),
    /// Serve Agent-to-Agent (A2A) 1.0 over HTTP for peer agents.
    A2a(A2aArgs),
    /// Create a new agent profile under `.kuibysheff/protected/agents/<id>/`.
    Init(InitArgs),
    /// Check availability of resources for a configured agent profile.
    Check(CheckArgs),
    /// Manage agent settings (CRUD) without exposing storage paths.
    Config(ConfigArgs),
    /// List agents and preview home output files.
    Agent(AgentArgs),
    /// Check MCP connections, discover tools, or call a tool.
    Mcp(McpProbeArgs),
    /// Launch the separate studio app when `kbshff-studio` is installed.
    Ui(UiArgs),
}

/// Shared identity: project root + agent id (canonical store under `.kuibysheff`).
#[derive(Debug, Clone, Parser)]
pub struct AgentIdentityArgs {
    /// Product/workspace directory that owns `.kuibysheff/`.
    #[arg(long, value_name = "DIR")]
    pub project_root: PathBuf,

    /// Agent id (letters/digits any language, spaces, `_`, `-`). Profile lives under
    /// `.kuibysheff/protected/agents/<id>/`.
    #[arg(long, value_name = "ID")]
    pub agent: String,
}

/// Arguments for a single agent worker run.
#[derive(Debug, Clone, Parser)]
pub struct RunArgs {
    #[command(flatten)]
    pub identity: AgentIdentityArgs,

    #[arg(
        long,
        value_name = "TEXT",
        default_value = "",
        required_unless_present = "continue_from"
    )]
    pub prompt: String,

    /// Resume from a saved chat transcript (`chat_history.json`).
    #[arg(long, value_name = "PATH")]
    pub continue_from: Option<PathBuf>,

    /// Optional orchestrator-supplied run identifier for invoice reconciliation.
    #[arg(long, value_name = "ID")]
    pub run_id: Option<String>,

    /// Optional home under `.kuibysheff/` (relative). Default: `homes/<agent>`.
    /// Absolute paths and paths under `protected/` are rejected.
    #[arg(long, value_name = "DIR")]
    pub home: Option<PathBuf>,

    #[arg(long, value_name = "PATH", num_args = 1.., action = clap::ArgAction::Append)]
    pub files: Vec<PathBuf>,

    /// Manifest of attachments already stored in the agent home.
    #[arg(long, value_name = "PATH")]
    pub attachments_manifest: Option<PathBuf>,

    /// Copy a file into the agent home and attach it to this turn. Repeatable.
    #[arg(long, value_name = "PATH", action = clap::ArgAction::Append)]
    pub attachment: Vec<PathBuf>,

    /// Keep images as downloadable files instead of sending them to the model.
    #[arg(long)]
    pub images_as_files: bool,

    #[arg(long)]
    pub max_iterations: Option<u32>,

    #[arg(long)]
    pub max_tokens: Option<u64>,

    #[arg(long)]
    pub max_duration_sec: Option<u64>,

    /// Override the monetary run limit (`CURRENCY:AMOUNT`, for example `USD:1.00`).
    #[arg(long, value_name = "CURRENCY:AMOUNT")]
    pub max_cost: Option<Money>,

    /// Persist the compacted chat window for this run.
    #[arg(long)]
    pub save_chat_history: bool,

    /// Stream progress events. Does not change the stdout `RunOutput` contract.
    #[arg(long, value_enum, default_value_t = ProgressOutput::Off)]
    pub progress: ProgressOutput,
}

/// Arguments for the ACP stdio server (no prompt; IDE drives turns).
#[derive(Debug, Clone, Parser)]
pub struct AcpArgs {
    /// Agent id. Profile under `.kuibysheff/protected/agents/<id>/`.
    #[arg(long, value_name = "ID")]
    pub agent: String,

    /// Fallback project root when the ACP client does not send session `cwd`.
    #[arg(long, value_name = "DIR")]
    pub project_root: Option<PathBuf>,

    /// Optional home under `.kuibysheff/` (relative). Default: `homes/<agent>`.
    #[arg(long, value_name = "DIR")]
    pub home: Option<PathBuf>,

    #[arg(long)]
    pub max_iterations: Option<u32>,

    #[arg(long)]
    pub max_tokens: Option<u64>,

    #[arg(long)]
    pub max_duration_sec: Option<u64>,

    /// Override the monetary per-prompt limit (`CURRENCY:AMOUNT`).
    #[arg(long, value_name = "CURRENCY:AMOUNT")]
    pub max_cost: Option<Money>,

    /// Persist the compacted chat window for each prompt turn.
    #[arg(long)]
    pub save_chat_history: bool,
}

/// Arguments for the A2A HTTP server (peer agents drive tasks).
#[derive(Debug, Clone, Parser)]
pub struct A2aArgs {
    #[command(flatten)]
    pub identity: AgentIdentityArgs,

    /// Optional home under `.kuibysheff/` (relative). Default: `homes/<agent>`.
    #[arg(long, value_name = "DIR")]
    pub home: Option<PathBuf>,

    /// Listen address. Non-loopback addresses require --token-env unless explicitly allowed.
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:8787")]
    pub bind: String,

    /// Absolute base URL advertised in the Agent Card `supportedInterfaces`.
    /// Defaults to `http://{bind}`.
    #[arg(long, value_name = "URL")]
    pub public_url: Option<String>,

    /// Env var holding a Bearer token required on `/jsonrpc` and `/rest`.
    /// When set, the process fails to start if the variable is missing/empty.
    /// The well-known Agent Card stays public and declares the scheme.
    #[arg(long, value_name = "ENV")]
    pub token_env: Option<String>,

    /// Allow non-loopback access without authentication. Use only with external protection.
    /// Does not disable --token-env or ignore an invalid token environment variable.
    #[arg(long)]
    pub allow_unauthenticated_external: bool,

    #[arg(long)]
    pub max_iterations: Option<u32>,

    #[arg(long)]
    pub max_tokens: Option<u64>,

    #[arg(long)]
    pub max_duration_sec: Option<u64>,

    /// Override the monetary per-task limit (`CURRENCY:AMOUNT`).
    #[arg(long, value_name = "CURRENCY:AMOUNT")]
    pub max_cost: Option<Money>,

    /// Persist the compacted chat window for each A2A task.
    #[arg(long)]
    pub save_chat_history: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_with_agent_identity() {
        let cli = Cli::try_parse_from([
            "agent",
            "run",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--prompt",
            "do work",
            "--files",
            "a.rs",
            "b.rs",
        ])
        .expect("parse args");

        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(args.prompt, "do work");
        assert_eq!(args.identity.agent, "demo");
        assert_eq!(args.identity.project_root, PathBuf::from("/proj"));
        assert_eq!(
            args.files,
            vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]
        );
        assert!(args.continue_from.is_none());
    }

    #[test]
    fn parses_run_continue_from_without_prompt() {
        let cli = Cli::try_parse_from([
            "agent",
            "run",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--continue-from",
            "/proj/.kuibysheff/homes/demo/logs/chat_history.json",
        ])
        .expect("parse continue-from");

        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected Run");
        };
        assert!(args.prompt.is_empty());
        assert_eq!(
            args.continue_from.as_deref(),
            Some(PathBuf::from("/proj/.kuibysheff/homes/demo/logs/chat_history.json").as_path())
        );
    }

    #[test]
    fn rejects_legacy_config_flag_on_run() {
        let err = Cli::try_parse_from([
            "agent",
            "run",
            "--config",
            "config.yaml",
            "--settings-dir",
            "settings",
            "--prompt",
            "x",
            "--home",
            "home",
        ])
        .expect_err("legacy flags removed");
        let rendered = err.to_string();
        assert!(
            rendered.contains("unexpected argument")
                || rendered.contains("unrecognized")
                || rendered.contains("--config"),
            "{rendered}"
        );
    }

    #[test]
    fn parses_init_with_project_root() {
        let cli = Cli::try_parse_from([
            "agent",
            "init",
            "my-agent",
            "--project-root",
            "/proj",
            "--force",
            "--interactive",
        ])
        .expect("parse init");

        let Some(Commands::Init(args)) = cli.command else {
            panic!("expected Init");
        };
        assert_eq!(args.agent_id, "my-agent");
        assert_eq!(args.project_root, PathBuf::from("/proj"));
        assert!(args.force);
        assert!(args.interactive);
    }

    #[test]
    fn parses_check_with_agent() {
        let cli = Cli::try_parse_from([
            "agent",
            "check",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--skip-provider",
            "--skip-mcp",
            "--skip-sandbox",
        ])
        .expect("parse check");

        let Some(Commands::Check(args)) = cli.command else {
            panic!("expected Check");
        };
        assert_eq!(args.identity.agent, "demo");
        assert!(args.skip_provider);
    }

    #[test]
    fn parses_config_show() {
        let cli = Cli::try_parse_from([
            "agent",
            "config",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--format",
            "json",
            "show",
        ])
        .expect("parse config");
        let Some(Commands::Config(args)) = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(args.format, ConfigFormat::Json);
        assert_eq!(args.identity.agent, "demo");
    }

    #[test]
    fn root_help_lists_commands() {
        let err = Cli::try_parse_from(["agent", "--help"]).expect_err("help is an error exit");
        let rendered = err.to_string();
        assert!(rendered.contains("run"), "{rendered}");
        assert!(rendered.contains("acp"), "{rendered}");
        assert!(rendered.contains("a2a"), "{rendered}");
        assert!(rendered.contains("init"), "{rendered}");
        assert!(rendered.contains("check"), "{rendered}");
        assert!(rendered.contains("config"), "{rendered}");
        assert!(rendered.contains("ui"), "{rendered}");
    }

    #[test]
    fn parses_ui_subcommand() {
        let cli = Cli::try_parse_from([
            "agent",
            "ui",
            "--project-root",
            "/proj",
            "--bind",
            "127.0.0.1:8791",
            "--open",
        ])
        .expect("parse ui");
        let Some(Commands::Ui(args)) = cli.command else {
            panic!("expected Ui");
        };
        assert_eq!(args.project_root, PathBuf::from("/proj"));
        assert_eq!(args.bind, "127.0.0.1:8791");
        assert!(args.open);
    }

    #[test]
    fn parses_run_progress_stderr_and_agent_list() {
        let cli = Cli::try_parse_from([
            "agent",
            "run",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--prompt",
            "work",
            "--progress",
            "stderr",
        ])
        .expect("parse run progress");
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(args.progress, ProgressOutput::Stderr);

        let cli = Cli::try_parse_from([
            "agent",
            "agent",
            "list",
            "--project-root",
            "/proj",
            "--format",
            "json",
        ])
        .expect("parse agent list");
        let Some(Commands::Agent(args)) = cli.command else {
            panic!("expected Agent");
        };
        let AgentCommand::List(list) = args.command else {
            panic!("expected list");
        };
        assert_eq!(list.format, ConfigFormat::Json);
    }

    #[test]
    fn parses_acp_subcommand() {
        let cli = Cli::try_parse_from([
            "agent",
            "acp",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--max-iterations",
            "3",
        ])
        .expect("parse acp");

        let Some(Commands::Acp(args)) = cli.command else {
            panic!("expected Acp");
        };
        assert_eq!(args.project_root, Some(PathBuf::from("/proj")));
        assert_eq!(args.agent, "demo");
        assert_eq!(args.max_iterations, Some(3));
    }

    #[test]
    fn parses_a2a_subcommand() {
        let cli = Cli::try_parse_from([
            "agent",
            "a2a",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--bind",
            "127.0.0.1:9000",
            "--public-url",
            "http://127.0.0.1:9000",
            "--token-env",
            "A2A_TOKEN",
            "--max-iterations",
            "5",
        ])
        .expect("parse a2a");

        let Some(Commands::A2a(args)) = cli.command else {
            panic!("expected A2a");
        };
        assert_eq!(args.identity.project_root, PathBuf::from("/proj"));
        assert_eq!(args.identity.agent, "demo");
        assert_eq!(args.bind, "127.0.0.1:9000");
        assert_eq!(args.public_url.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(args.token_env.as_deref(), Some("A2A_TOKEN"));
        assert!(!args.allow_unauthenticated_external);
        assert_eq!(args.max_iterations, Some(5));
    }

    #[test]
    fn parses_a2a_external_auth_exception() {
        let args = A2aArgs::try_parse_from([
            "a2a",
            "--project-root",
            "/proj",
            "--agent",
            "demo",
            "--allow-unauthenticated-external",
            "--token-env",
            "A2A_TOKEN",
        ])
        .expect("parse exception with token");
        assert!(args.allow_unauthenticated_external);
        assert_eq!(args.token_env.as_deref(), Some("A2A_TOKEN"));
    }

    #[test]
    fn parses_no_subcommand() {
        let cli = Cli::try_parse_from(["kbshff"]).expect("parse empty");
        assert!(cli.command.is_none());
    }
}
