//! `kbshff mcp` — verify connections and use tools on saved MCP servers.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use super::config::ConfigFormat;

/// Arguments for `kbshff mcp` (operator probe; not an orchestrator entrypoint).
#[derive(Debug, Parser)]
pub struct McpProbeArgs {
    /// Project directory for a saved server.
    #[arg(long, global = true, requires = "agent", value_name = "DIR")]
    pub project_root: Option<PathBuf>,

    /// Agent profile for a saved server.
    #[arg(long, global = true, requires = "project_root", value_name = "ID")]
    pub agent: Option<String>,

    #[arg(long, global = true, value_enum, default_value_t = ConfigFormat::Json)]
    pub format: ConfigFormat,

    #[command(subcommand)]
    pub command: McpProbeCommand,
}

#[derive(Debug, Subcommand)]
pub enum McpProbeCommand {
    /// Check Streamable HTTP initialization and report any authorization challenge.
    Check {
        /// HTTP MCP endpoint to check before saving it.
        #[arg(long, required_unless_present = "server", conflicts_with = "server")]
        url: Option<String>,
        /// Server from the selected agent profile.
        #[arg(long, requires_all = ["project_root", "agent"], value_name = "NAME")]
        server: Option<String>,
        /// Time allowed for initialization, in milliseconds.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_ms: Option<u64>,
    },
    /// Connect each saved server (or one `--server`) and list tool schemas.
    Discover {
        #[arg(long, value_name = "NAME")]
        server: Option<String>,
    },
    /// Call one tool. Arguments JSON is read from stdin (`{}` when stdin is empty).
    Call {
        #[arg(long, value_name = "NAME")]
        server: String,
        #[arg(long, value_name = "NAME")]
        tool: String,
    },
}
