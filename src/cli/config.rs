//! `config` management CLI (CRUD over the protected agent profile).

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use super::AgentIdentityArgs;

/// Output format for management commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ConfigFormat {
    #[default]
    Text,
    Json,
}

/// Top-level `config` arguments.
#[derive(Debug, Parser)]
pub struct ConfigArgs {
    #[command(flatten)]
    pub identity: AgentIdentityArgs,

    #[arg(long, value_enum, default_value_t = ConfigFormat::Text)]
    pub format: ConfigFormat,

    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Copy external config/settings into the protected agent profile.
    Import(ImportArgs),
    /// Show a short profile summary.
    Show,
    /// Read or replace the whole agent config document (secrets stay redacted).
    #[command(subcommand)]
    Document(DocumentCmd),
    /// Write a profile `.env` secret. The value is read from stdin, not argv.
    #[command(subcommand)]
    Secret(SecretCmd),
    #[command(subcommand)]
    Provider(ProviderCmd),
    #[command(subcommand)]
    Limits(LimitsCmd),
    #[command(subcommand)]
    Access(AccessCmd),
    #[command(subcommand)]
    Mcp(McpCmd),
    #[command(subcommand)]
    Billing(BillingCmd),
    /// Event-MCP middleware configuration.
    #[command(name = "event-mcp", subcommand)]
    EventMcp(EventMcpCmd),
    #[command(subcommand)]
    Skill(SkillCmd),
    #[command(subcommand)]
    Prompt(PromptCmd),
    #[command(subcommand)]
    Rules(RulesCmd),
    #[command(subcommand)]
    Tools(ToolsCmd),
}

#[derive(Debug, Parser)]
pub struct ImportArgs {
    /// External config file or settings/agent directory bundle.
    #[arg(long, value_name = "PATH")]
    pub from: PathBuf,
    /// Overwrite an existing non-empty profile (needed only when replacing `agent-config.yaml`).
    #[arg(long)]
    pub force: bool,
    /// Import only settings (`master_prompt.md`, `skills.dsl`, `rules.md`, skill packages).
    ///
    /// Skips `agent-config.yaml` even if the bundle contains one. Safe to re-run on a
    /// live Studio profile without `--force` — model, MCP, and limits stay untouched.
    #[arg(long)]
    pub settings_only: bool,
    /// When importing `agent-config.yaml`, also replace live `provider` and `limits`.
    ///
    /// Default keeps those operator-tuned fields from the existing profile.
    #[arg(long)]
    pub replace_runtime: bool,
}

#[derive(Debug, Subcommand)]
pub enum ProviderCmd {
    Get,
    Set {
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        max_retries: Option<u32>,
        /// Reasoning effort sent as `reasoning_effort`.
        #[arg(long)]
        effort: Option<String>,
        /// Provider thinking flag sent as `thinking`.
        #[arg(long)]
        thinking: Option<bool>,
    },
}

#[derive(Debug, Subcommand)]
pub enum LimitsCmd {
    Get,
    Set {
        #[arg(long)]
        max_iterations: Option<u32>,
        #[arg(long)]
        max_tokens: Option<u64>,
        #[arg(long)]
        max_duration_sec: Option<u64>,
        #[arg(long, value_name = "CURRENCY:AMOUNT")]
        max_cost: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AccessCmd {
    Get,
    /// Replace the entire `access` section from a YAML/JSON file.
    Set {
        #[arg(long, value_name = "FILE")]
        from_file: PathBuf,
    },
    #[command(subcommand)]
    Builtins(BuiltinsCmd),
}

#[derive(Debug, Subcommand)]
pub enum BuiltinsCmd {
    List,
    Add { tool: String },
    Remove { tool: String },
}

#[derive(Debug, Subcommand)]
pub enum McpCmd {
    List,
    Get {
        name: String,
    },
    Add {
        #[arg(long)]
        name: String,
        #[command(flatten)]
        connection: Box<McpConnectionArgs>,
    },
    Set {
        name: String,
        #[command(flatten)]
        connection: Box<McpConnectionArgs>,
        /// Remove an HTTP header (repeatable).
        #[arg(long, value_name = "HEADER")]
        remove_header: Vec<String>,
        /// Remove a stdio environment variable (repeatable).
        #[arg(long, value_name = "NAME")]
        remove_env: Vec<String>,
        /// Disable OAuth for the HTTP server.
        #[arg(long)]
        clear_oauth: bool,
    },
    Remove {
        name: String,
    },
    /// Connect and list discovered tools.
    Tools {
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Debug, Default, clap::Args)]
pub struct McpConnectionArgs {
    #[arg(long, conflicts_with = "url")]
    pub command: Option<String>,
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    pub args: Vec<String>,
    #[arg(long)]
    pub url: Option<String>,
    #[arg(long = "env", value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// Read a stdio variable from the agent's environment (repeatable).
    #[arg(long, value_name = "NAME=VAR")]
    pub env_from: Vec<String>,
    #[arg(long = "header", value_name = "NAME=VALUE")]
    pub headers: Vec<String>,
    /// Read an HTTP header value from the agent's environment (repeatable).
    #[arg(long, value_name = "HEADER=VAR")]
    pub header_env: Vec<String>,
    /// Send Authorization: Bearer using a token from this variable.
    #[arg(long, value_name = "VAR")]
    pub bearer_token_env: Option<String>,
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    #[arg(long)]
    pub timeout_ms: Option<u64>,
    /// Enable OAuth with server discovery and dynamic registration when available.
    #[arg(long)]
    pub oauth: bool,
    #[arg(long, conflicts_with = "oauth_client_metadata_url")]
    pub oauth_client_id: Option<String>,
    #[arg(long)]
    pub oauth_client_metadata_url: Option<String>,
    #[arg(long, value_name = "VAR")]
    pub oauth_client_secret_env: Option<String>,
    #[arg(long, value_name = "SCOPE")]
    pub oauth_scope: Vec<String>,
    #[arg(long)]
    pub oauth_redirect_port: Option<u16>,
    #[arg(long)]
    pub oauth_token_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum BillingCmd {
    Get,
    Set {
        #[arg(long, value_name = "FILE")]
        from_file: Option<PathBuf>,
        #[arg(long)]
        provider_id: Option<String>,
        #[arg(long)]
        currency: Option<String>,
        #[arg(long)]
        mcp_target: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum EventMcpCmd {
    Get,
    Set {
        #[arg(long, value_name = "FILE")]
        from_file: PathBuf,
    },
}

/// `config document` — whole-profile read and secret-preserving write.
#[derive(Debug, Subcommand)]
pub enum DocumentCmd {
    Get,
    /// Replace the profile from JSON `{ "config": ..., "clear_api_key": bool }` on stdin or `--from-file`.
    Set {
        /// JSON file. When omitted, the document is read from stdin.
        #[arg(long, value_name = "FILE")]
        from_file: Option<PathBuf>,
        /// Drop an inline `provider.api_key` even when the body leaves it null.
        #[arg(long)]
        clear_api_key: bool,
    },
}

/// `config secret` — profile `.env` values.
#[derive(Debug, Subcommand)]
pub enum SecretCmd {
    /// Set `KEY` from stdin (a single trailing newline is stripped).
    Set {
        #[arg(long, value_name = "NAME")]
        key: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillCmd {
    List,
    Get {
        name: String,
    },
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        policy: String,
        #[arg(long = "tool", required = true)]
        tools: Vec<String>,
    },
    Set {
        name: String,
        #[arg(long)]
        policy: Option<String>,
        #[arg(long = "tool")]
        tools: Vec<String>,
    },
    Remove {
        name: String,
    },
    /// Replace the catalog from JSON `{ "skills": [...] }` on stdin.
    ///
    /// An optional `body` field writes or clears `skills/<name>/skill.md`.
    /// Omitting `body` leaves an existing skill folder in place.
    Replace,
    #[command(subcommand)]
    Tools(SkillToolsCmd),
    /// Read or write `skills/<name>/skill.md`.
    #[command(subcommand)]
    Body(SkillBodyCmd),
    /// List, read, write, or remove companion files inside a skill folder.
    #[command(subcommand)]
    File(SkillFileCmd),
}

#[derive(Debug, Subcommand)]
pub enum SkillBodyCmd {
    Get {
        name: String,
    },
    Set {
        name: String,
        #[arg(long, conflicts_with_all = ["file", "stdin"])]
        text: Option<String>,
        #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "stdin"])]
        file: Option<PathBuf>,
        /// Read skill.md from stdin.
        #[arg(long, conflicts_with_all = ["text", "file"])]
        stdin: bool,
    },
    Clear {
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillFileCmd {
    List {
        skill: String,
    },
    Get {
        skill: String,
        path: String,
    },
    Put {
        skill: String,
        path: String,
        #[arg(long, conflicts_with_all = ["file", "stdin"])]
        text: Option<String>,
        #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "stdin"])]
        file: Option<PathBuf>,
        /// Read the file body from stdin.
        #[arg(long, conflicts_with_all = ["text", "file"])]
        stdin: bool,
    },
    Remove {
        skill: String,
        path: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillToolsCmd {
    Add { skill: String, tools: Vec<String> },
    Remove { skill: String, tools: Vec<String> },
}

#[derive(Debug, Subcommand)]
pub enum PromptCmd {
    Get,
    Set {
        #[arg(long, conflicts_with_all = ["file", "stdin"])]
        text: Option<String>,
        #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "stdin"])]
        file: Option<PathBuf>,
        /// Read the full prompt from stdin.
        #[arg(long, conflicts_with_all = ["text", "file"])]
        stdin: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum RulesCmd {
    Get,
    Set {
        #[arg(long, conflicts_with_all = ["file", "stdin"])]
        text: Option<String>,
        #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "stdin"])]
        file: Option<PathBuf>,
        /// Read the full rules text from stdin.
        #[arg(long, conflicts_with_all = ["text", "file"])]
        stdin: bool,
    },
    Clear,
}

#[derive(Debug, Subcommand)]
pub enum ToolsCmd {
    /// Show effective tool allowlist (access ∩ skills [∩ discovered MCP]).
    Effective {
        /// Connect MCP servers to resolve discovered tools.
        #[arg(long)]
        connect: bool,
    },
}
