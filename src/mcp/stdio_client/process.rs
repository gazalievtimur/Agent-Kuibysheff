//! Stdio MCP child: spawn, sandbox cwd, NDJSON framing, and shutdown.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::fs;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::registry::McpIsolationContext;
use crate::config::McpStdioConfig;
use crate::mcp::Error;
use crate::project_paths::{is_protected_path, mcp_runtime_dir};
use crate::sandbox::SandboxRunner;

/// Maximum NDJSON frame size (JSON payload + trailing newline), matching SSE buffer default.
const MAX_STDIO_FRAME_BYTES: usize = 1024 * 1024;

pub(super) struct McpStdioClient {
    server_name: String,
    pub(super) timeout: Duration,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    next_id: AtomicU64,
}

/// Continuously drains MCP stderr so a verbose server cannot fill the pipe and deadlock.
fn spawn_stderr_drain(server_name: String, stderr: ChildStderr) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_end();
                    if !trimmed.is_empty() {
                        debug!(server = %server_name, stderr = %trimmed, "mcp server stderr");
                    }
                }
                Err(error) => {
                    warn!(
                        server = %server_name,
                        error = %error,
                        "mcp stderr drain stopped"
                    );
                    break;
                }
            }
        }
    });
}

/// Fail closed unless an OS sandbox is available for stdio MCP children.
pub(super) fn ensure_stdio_sandbox_available(isolation: &McpIsolationContext) -> Result<(), Error> {
    // Legacy/test connects without a project root skip the OS sandbox gate.
    if isolation.project_root.is_none() {
        return Ok(());
    }
    if std::env::var_os("KUIBYSHEFF_ALLOW_UNSANDBOXED_MCP").is_some() {
        warn!(
            "KUIBYSHEFF_ALLOW_UNSANDBOXED_MCP is set; stdio MCP runs without OS sandbox (dev only)"
        );
        return Ok(());
    }
    let runner = SandboxRunner::platform_default();
    let label = if isolation.agent_id.is_empty() {
        "stdio".to_string()
    } else {
        isolation.agent_id.clone()
    };
    runner.probe().map_err(|err| Error::SandboxUnavailable {
        server: label,
        reason: err.to_string(),
    })?;
    Ok(())
}

fn resolve_isolated_cwd(
    server_name: &str,
    cfg: &McpStdioConfig,
    isolation: &McpIsolationContext,
) -> Result<PathBuf, Error> {
    let Some(project_root) = isolation.project_root.as_deref() else {
        if let Some(cwd) = &cfg.cwd {
            return Ok(cwd.clone());
        }
        return Ok(std::env::temp_dir()
            .join("kuibysheff-mcp")
            .join(server_name));
    };
    if isolation.agent_id.is_empty() {
        return Err(Error::IsolationDenied {
            server: server_name.to_string(),
            reason: "agent id required for MCP runtime cwd".to_string(),
        });
    }
    let runtime =
        mcp_runtime_dir(project_root, &isolation.agent_id, server_name).map_err(|err| {
            Error::IsolationDenied {
                server: server_name.to_string(),
                reason: err.to_string(),
            }
        })?;
    if let Some(configured) = &cfg.cwd {
        let resolved = if configured.is_absolute() {
            configured.clone()
        } else {
            runtime.join(configured)
        };
        if is_protected_path(project_root, &resolved) {
            return Err(Error::IsolationDenied {
                server: server_name.to_string(),
                reason: "mcp.cwd must not point into the protected agent store".to_string(),
            });
        }
        if !crate::project_paths::path_is_within(&runtime, &resolved) {
            return Err(Error::IsolationDenied {
                server: server_name.to_string(),
                reason: "mcp.cwd must resolve under mcp-runtime for this agent".to_string(),
            });
        }
        return Ok(resolved);
    }
    Ok(runtime)
}

fn reject_protected_paths(
    server_name: &str,
    cfg: &McpStdioConfig,
    child_cwd: &Path,
    isolation: &McpIsolationContext,
) -> Result<(), Error> {
    let Some(root) = isolation.project_root.as_deref() else {
        return Ok(());
    };
    if is_protected_path(root, child_cwd) {
        return Err(Error::IsolationDenied {
            server: server_name.to_string(),
            reason: "MCP cwd is inside the protected agent store".to_string(),
        });
    }
    let cmd_path = Path::new(&cfg.command);
    if cmd_path.is_absolute() && is_protected_path(root, cmd_path) {
        return Err(Error::IsolationDenied {
            server: server_name.to_string(),
            reason: "MCP command path is inside the protected agent store".to_string(),
        });
    }
    Ok(())
}

/// Prefer configured `cwd` (joined to `config_dir` when relative), otherwise
/// `config_dir` itself.
#[must_use]
#[allow(dead_code)] // retained for unit tests of relative cwd resolution
fn resolve_child_cwd(cfg: &McpStdioConfig, config_dir: Option<&Path>) -> Option<PathBuf> {
    cfg.cwd
        .as_ref()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else if let Some(dir) = config_dir {
                dir.join(p)
            } else {
                p.clone()
            }
        })
        .or_else(|| config_dir.map(Path::to_path_buf))
}

fn resolve_against_base(raw: &str, base: Option<&Path>) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(dir) = base {
        return dir.join(path);
    }
    path.to_path_buf()
}

/// Whether `command` should be path-resolved (not a bare PATH lookup name).
///
/// Bare names like `node` keep a single component and are not absolute.
#[must_use]
fn stdio_command_is_path_like(command: &str) -> bool {
    let path = Path::new(command);
    path.is_absolute() || path.components().count() > 1
}

/// Whether an arg should be path-resolved against the child cwd.
///
/// Path-like iff absolute **or** contains `/` or `\`; bare tokens (flags, ids)
/// are left unchanged.
#[must_use]
fn stdio_arg_is_path_like(arg: &str) -> bool {
    let path = Path::new(arg);
    path.is_absolute() || arg.contains('/') || arg.contains('\\')
}

/// Split `alias=dir` style args (e.g. code-index `--path cf=C:\repo`).
///
/// Left side must be a bare alias (no path separators). Right side must be
/// path-like. Plain `KEY=value` env-style tokens without path chars are ignored.
#[must_use]
fn split_alias_path_arg(arg: &str) -> Option<(&str, &str)> {
    let (alias, path) = arg.split_once('=')?;
    if alias.is_empty() || alias.contains('/') || alias.contains('\\') {
        return None;
    }
    if !stdio_arg_is_path_like(path) {
        return None;
    }
    Some((alias, path))
}

/// Resolve stdio `command` to an [`OsString`] (no lossy UTF-8 conversion).
#[must_use]
fn resolve_stdio_command(command: &str, child_cwd: Option<&Path>) -> OsString {
    if stdio_command_is_path_like(command) {
        resolve_against_base(command, child_cwd).into_os_string()
    } else {
        // Bare executable name (e.g. "node", "python") — keep for PATH lookup.
        OsString::from(command)
    }
}

/// Resolve one stdio arg to an [`OsString`] (no lossy UTF-8 conversion).
///
/// Preserves `alias=path` forms used by code-index multi-repo `--path`: only the
/// path side is resolved, so `cf=C:\repo` is not joined as a relative token under
/// `mcp-runtime/...` (which would rewrite the alias to that runtime path).
#[must_use]
fn resolve_stdio_arg(arg: &str, child_cwd: Option<&Path>) -> OsString {
    if let Some((alias, path)) = split_alias_path_arg(arg) {
        let resolved = resolve_against_base(path, child_cwd);
        let mut out = OsString::from(alias);
        out.push("=");
        out.push(resolved.as_os_str());
        return out;
    }
    if stdio_arg_is_path_like(arg) {
        resolve_against_base(arg, child_cwd).into_os_string()
    } else {
        OsString::from(arg)
    }
}

impl McpStdioClient {
    pub(super) async fn connect_isolated(
        server_name: &str,
        cfg: &McpStdioConfig,
        timeout_ms: u64,
        isolation: &McpIsolationContext,
    ) -> Result<Self, Error> {
        let child_cwd = resolve_isolated_cwd(server_name, cfg, isolation)?;
        reject_protected_paths(server_name, cfg, &child_cwd, isolation)?;

        let command = resolve_stdio_command(&cfg.command, Some(child_cwd.as_path()));
        let args: Vec<OsString> = cfg
            .args
            .iter()
            .map(|arg| resolve_stdio_arg(arg, Some(child_cwd.as_path())))
            .collect();

        fs::create_dir_all(&child_cwd)
            .await
            .map_err(|source| Error::Spawn {
                server: server_name.to_string(),
                source,
            })?;

        let mut cmd = Command::new(&command);
        cmd.args(&args);
        cmd.current_dir(&child_cwd);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        cmd.env_clear();
        if let Ok(path) = std::env::var("PATH") {
            cmd.env("PATH", path);
        }
        if let Ok(system_root) = std::env::var("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        if let Ok(windir) = std::env::var("WINDIR") {
            cmd.env("WINDIR", windir);
        }
        cmd.env("HOME", &child_cwd);
        cmd.env("TMP", &child_cwd);
        cmd.env("TEMP", &child_cwd);
        for k in cfg.env.keys().chain(cfg.env_from.keys()) {
            if crate::access::is_forbidden_inherit_env_key(k) {
                return Err(Error::IsolationDenied {
                    server: server_name.to_string(),
                    reason: format!("forbidden MCP env key `{k}`"),
                });
            }
        }
        cmd.envs(&cfg.env);
        for (key, variable) in &cfg.env_from {
            if crate::access::is_forbidden_inherit_env_key(variable) {
                return Err(Error::IsolationDenied {
                    server: server_name.to_string(),
                    reason: format!("forbidden MCP source env key `{variable}`"),
                });
            }
            cmd.env(key, crate::mcp::connection_env(server_name, variable)?);
        }

        let mut child = cmd.spawn().map_err(|source| Error::Spawn {
            server: server_name.to_string(),
            source,
        })?;
        let stdin = child.stdin.take().ok_or_else(|| Error::MissingPipe {
            server: server_name.to_string(),
            pipe: "stdin".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| Error::MissingPipe {
            server: server_name.to_string(),
            pipe: "stdout".to_string(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| Error::MissingPipe {
            server: server_name.to_string(),
            pipe: "stderr".to_string(),
        })?;
        spawn_stderr_drain(server_name.to_string(), stderr);

        Ok(Self {
            server_name: server_name.to_string(),
            timeout: Duration::from_millis(timeout_ms),
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
            next_id: AtomicU64::new(1),
        })
    }

    #[allow(dead_code)] // thin wrapper used by older unit tests
    async fn connect(
        server_name: &str,
        cfg: &McpStdioConfig,
        timeout_ms: u64,
        config_dir: Option<&Path>,
    ) -> Result<Self, Error> {
        let mut isolation = McpIsolationContext::default();
        if let Some(dir) = config_dir {
            isolation.project_root = dir.parent().map(|p| p.to_path_buf());
        }
        Self::connect_isolated(server_name, cfg, timeout_ms, &isolation).await
    }

    /// Close stdin, wait for exit (with kill fallback), and log the status.
    pub(super) async fn shutdown(&mut self) {
        // Close pipes so a well-behaved server can exit on EOF.
        self.stdin.take();
        self.stdout.take();
        let Some(child) = self.child.take() else {
            return;
        };
        shutdown_stdio_child(&self.server_name, child, self.timeout).await;
    }

    pub(super) async fn initialize(&mut self) -> Result<(), Error> {
        let params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "agent_Kuibysheff",
                "version": "0.1.0"
            }
        });
        let _ = self.request("initialize", params).await?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    pub(super) async fn list_tools(&mut self) -> Result<Vec<String>, Error> {
        let response = self.request("tools/list", json!({})).await?;
        Ok(crate::mcp::tool_names_from_list_result(&response))
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), Error> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&payload).await
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_frame(&payload).await?;

        let server = self.server_name.clone();
        let method_name = method.to_string();
        let timeout_duration = self.timeout;
        let fut = self.wait_for_response(id);
        timeout(timeout_duration, fut)
            .await
            .map_err(|_| Error::Timeout {
                server,
                method: method_name,
            })?
    }

    async fn wait_for_response(&mut self, target_id: u64) -> Result<Value, Error> {
        loop {
            let message = self.read_frame().await?;
            let Some(id_value) = message.get("id") else {
                continue;
            };
            if id_value.as_u64() != Some(target_id) {
                continue;
            }

            if let Some(err) = message.get("error") {
                return Err(Error::Protocol {
                    server: self.server_name.clone(),
                    error: err.to_string(),
                });
            }

            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn write_frame(&mut self, payload: &Value) -> Result<(), Error> {
        let frame = encode_ndjson_frame(payload, &self.server_name)?;
        let stdin = self.stdin.as_mut().ok_or_else(|| Error::Protocol {
            server: self.server_name.clone(),
            error: "stdio client already shut down".to_string(),
        })?;
        stdin.write_all(&frame).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<Value, Error> {
        let stdout = self.stdout.as_mut().ok_or_else(|| Error::Protocol {
            server: self.server_name.clone(),
            error: "stdio client already shut down".to_string(),
        })?;
        let line = read_ndjson_line_bytes(stdout, &self.server_name).await?;
        decode_ndjson_line(&line, &self.server_name)
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        if self.child.is_none() {
            return;
        }
        // Cannot await wait()/kill() in Drop. Close stdin and rely on kill_on_drop(true).
        warn!(
            server = %self.server_name,
            "MCP stdio client dropped without shutdown; child termination is best-effort"
        );
        self.stdin.take();
        self.stdout.take();
    }
}

/// Close-stdin → wait(timeout) → kill → wait. Logs exit code/signal (never env).
async fn shutdown_stdio_child(server_name: &str, mut child: Child, grace: Duration) {
    match timeout(grace, child.wait()).await {
        Ok(Ok(status)) => {
            log_child_exit(server_name, status, false);
            return;
        }
        Ok(Err(error)) => {
            warn!(
                server = %server_name,
                error = %error,
                "MCP stdio child wait failed"
            );
            return;
        }
        Err(_) => {
            warn!(
                server = %server_name,
                grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX),
                "MCP stdio child did not exit after stdin close; killing"
            );
        }
    }

    if let Err(error) = child.start_kill() {
        warn!(
            server = %server_name,
            error = %error,
            "MCP stdio child kill failed"
        );
        return;
    }

    match timeout(grace, child.wait()).await {
        Ok(Ok(status)) => log_child_exit(server_name, status, true),
        Ok(Err(error)) => {
            warn!(
                server = %server_name,
                error = %error,
                "MCP stdio child wait after kill failed"
            );
        }
        Err(_) => {
            warn!(
                server = %server_name,
                "MCP stdio child did not exit after kill"
            );
        }
    }
}

fn log_child_exit(server_name: &str, status: ExitStatus, killed: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            debug!(
                server = %server_name,
                signal,
                killed,
                "MCP stdio child exited by signal"
            );
            return;
        }
    }
    debug!(
        server = %server_name,
        exit_code = ?status.code(),
        killed,
        "MCP stdio child exited"
    );
}

/// Encode a JSON-RPC message as one NDJSON line (`json\n`).
fn encode_ndjson_frame(payload: &Value, server: &str) -> Result<Vec<u8>, Error> {
    let body = serde_json::to_vec(payload)?;
    if body.len().saturating_add(1) > MAX_STDIO_FRAME_BYTES {
        return Err(Error::Protocol {
            server: server.to_string(),
            error: "MCP stdio frame exceeds max size".to_string(),
        });
    }
    let mut out = body;
    out.push(b'\n');
    Ok(out)
}

/// Parse one NDJSON line (optional trailing `\r` / `\n`).
fn decode_ndjson_line(line: &[u8], server: &str) -> Result<Value, Error> {
    let line = strip_trailing_line_ending(line);
    if looks_like_content_length_framing(line) {
        return Err(Error::Protocol {
            server: server.to_string(),
            error: "expected NDJSON, got Content-Length framing".to_string(),
        });
    }
    Ok(serde_json::from_slice(line)?)
}

fn strip_trailing_line_ending(mut line: &[u8]) -> &[u8] {
    if line.last() == Some(&b'\n') {
        line = &line[..line.len() - 1];
    }
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    line
}

fn looks_like_content_length_framing(line: &[u8]) -> bool {
    const PREFIX: &[u8] = b"content-length:";
    let trimmed = trim_ascii_whitespace_start(line);
    trimmed.len() >= PREFIX.len() && trimmed[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
}

fn trim_ascii_whitespace_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// Read one newline-delimited frame with a hard size cap (DoS guard).
async fn read_ndjson_line_bytes<R>(reader: &mut R, server: &str) -> Result<Vec<u8>, Error>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Err(Error::Protocol {
                    server: server.to_string(),
                    error: "unexpected EOF from MCP server".to_string(),
                });
            }
            return Ok(buf);
        }

        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let end = pos + 1;
            if buf.len().saturating_add(end) > MAX_STDIO_FRAME_BYTES {
                return Err(Error::Protocol {
                    server: server.to_string(),
                    error: "MCP stdio frame exceeds max size".to_string(),
                });
            }
            buf.extend_from_slice(&chunk[..end]);
            reader.consume(end);
            return Ok(buf);
        }

        if buf.len().saturating_add(chunk.len()) > MAX_STDIO_FRAME_BYTES {
            return Err(Error::Protocol {
                server: server.to_string(),
                error: "MCP stdio frame exceeds max size".to_string(),
            });
        }
        let n = chunk.len();
        buf.extend_from_slice(chunk);
        reader.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn resolve_child_cwd_joins_relative_to_config_dir() {
        let cfg = McpStdioConfig {
            command: "node".into(),
            args: vec![],
            env: HashMap::new(),
            cwd: Some(PathBuf::from("servers/demo")),
            env_from: Default::default(),
        };
        let config_dir = Path::new("configs");
        assert_eq!(
            resolve_child_cwd(&cfg, Some(config_dir)),
            Some(PathBuf::from("configs").join("servers/demo"))
        );
    }

    #[test]
    fn resolve_child_cwd_keeps_absolute() {
        #[cfg(windows)]
        let abs = PathBuf::from(r"C:\mcp\cwd");
        #[cfg(not(windows))]
        let abs = PathBuf::from("/mcp/cwd");
        let cfg = McpStdioConfig {
            command: "node".into(),
            args: vec![],
            env: HashMap::new(),
            cwd: Some(abs.clone()),
            env_from: Default::default(),
        };
        assert_eq!(
            resolve_child_cwd(&cfg, Some(Path::new("configs"))),
            Some(abs)
        );
    }

    #[test]
    fn resolve_child_cwd_falls_back_to_config_dir() {
        let cfg = McpStdioConfig {
            command: "node".into(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
            env_from: Default::default(),
        };
        assert_eq!(
            resolve_child_cwd(&cfg, Some(Path::new("configs"))),
            Some(PathBuf::from("configs"))
        );
        assert_eq!(resolve_child_cwd(&cfg, None), None);
    }

    #[test]
    fn resolve_stdio_arg_preserves_alias_absolute_path() {
        #[cfg(windows)]
        let absolute = r"C:\ЛВИ\УТ";
        #[cfg(not(windows))]
        let absolute = "/data/ut";
        let arg = format!("cf={absolute}");
        let base = Path::new("mcp-runtime/agent/code-index");
        assert_eq!(
            resolve_stdio_arg(&arg, Some(base)),
            OsString::from(format!("cf={absolute}"))
        );
    }

    #[test]
    fn resolve_stdio_arg_resolves_alias_relative_path() {
        let base = Path::new("mcp-runtime/agent/code-index");
        assert_eq!(resolve_stdio_arg("cf=../src", Some(base)), {
            let mut out = OsString::from("cf=");
            out.push(base.join("../src").as_os_str());
            out
        });
    }

    #[test]
    fn resolve_stdio_arg_leaves_non_path_key_value() {
        let base = Path::new("mcp-runtime/agent/code-index");
        assert_eq!(
            resolve_stdio_arg("MODE=readonly", Some(base)),
            OsString::from("MODE=readonly")
        );
    }

    #[test]
    fn resolve_stdio_command_keeps_bare_name() {
        assert_eq!(
            resolve_stdio_command("node", Some(Path::new("base"))),
            OsString::from("node")
        );
    }

    #[test]
    fn resolve_stdio_command_joins_path_like() {
        let base = Path::new("base");
        assert_eq!(
            resolve_stdio_command("./bin/server", Some(base)),
            base.join("./bin/server").into_os_string()
        );
    }

    #[test]
    fn resolve_stdio_arg_rewrites_path_like_only() {
        let base = Path::new("base");
        assert_eq!(
            resolve_stdio_arg("./scripts/x.js", Some(base)),
            base.join("./scripts/x.js").into_os_string()
        );
        assert_eq!(
            resolve_stdio_arg("--verbose", Some(base)),
            OsString::from("--verbose")
        );
        assert_eq!(
            resolve_stdio_arg("event", Some(base)),
            OsString::from("event")
        );
    }

    #[test]
    fn encode_ndjson_produces_single_trailing_newline_without_headers() {
        let payload = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let frame = encode_ndjson_frame(&payload, "test").expect("encode");
        assert!(frame.ends_with(b"\n"));
        assert_eq!(frame.iter().filter(|&&b| b == b'\n').count(), 1);
        let text = std::str::from_utf8(&frame).expect("utf8");
        assert!(!text.to_ascii_lowercase().contains("content-length"));
        let parsed: Value =
            serde_json::from_slice(strip_trailing_line_ending(&frame)).expect("json");
        assert_eq!(parsed, payload);
    }

    #[test]
    fn decode_ndjson_accepts_lf_and_crlf() {
        let lf = br#"{"ok":true}
"#;
        let crlf = b"{\"ok\":true}\r\n";
        assert_eq!(
            decode_ndjson_line(lf, "test").expect("lf"),
            json!({"ok": true})
        );
        assert_eq!(
            decode_ndjson_line(crlf, "test").expect("crlf"),
            json!({"ok": true})
        );
    }

    #[test]
    fn decode_rejects_content_length_framing() {
        let line = b"Content-Length: 12\r\n";
        let err = decode_ndjson_line(line, "srv").expect_err("content-length");
        match err {
            Error::Protocol { server, error } => {
                assert_eq!(server, "srv");
                assert!(error.contains("expected NDJSON, got Content-Length framing"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn encode_rejects_oversized_frame() {
        // Compact JSON of a large string exceeds the frame budget.
        let huge = "x".repeat(MAX_STDIO_FRAME_BYTES);
        let payload = json!({ "data": huge });
        let err = encode_ndjson_frame(&payload, "srv").expect_err("oversize");
        match err {
            Error::Protocol { error, .. } => {
                assert!(error.contains("MCP stdio frame exceeds max size"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_rejects_oversized_line() {
        let mut oversized = vec![b'a'; MAX_STDIO_FRAME_BYTES];
        oversized.push(b'\n');
        let mut reader = BufReader::new(oversized.as_slice());
        let err = read_ndjson_line_bytes(&mut reader, "srv")
            .await
            .expect_err("oversize");
        match err {
            Error::Protocol { error, .. } => {
                assert!(error.contains("MCP stdio frame exceeds max size"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_and_decode_roundtrip_line() {
        let data = br#"{"jsonrpc":"2.0","id":1,"result":{}}
"#;
        let mut reader = BufReader::new(data.as_slice());
        let line = read_ndjson_line_bytes(&mut reader, "test")
            .await
            .expect("read");
        let value = decode_ndjson_line(&line, "test").expect("decode");
        assert_eq!(value["id"], 1);
    }

    #[tokio::test]
    async fn shutdown_stdio_child_exits_after_stdin_close() {
        let mut child = hang_or_echo_command(false)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn");
        drop(child.stdin.take());
        drop(child.stdout.take());
        let pid = child.id().expect("pid");
        shutdown_stdio_child("graceful", child, Duration::from_secs(5)).await;
        assert!(
            !process_alive(pid),
            "pid {pid} should be gone after stdin-close shutdown"
        );
    }

    #[tokio::test]
    async fn shutdown_stdio_child_kills_hung_process() {
        let mut child = hang_or_echo_command(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn hang");
        drop(child.stdin.take());
        let pid = child.id().expect("pid");
        shutdown_stdio_child("hang", child, Duration::from_millis(200)).await;
        assert!(
            !process_alive(pid),
            "hung pid {pid} should be gone after kill"
        );
    }

    /// `hang == false`: process exits when stdin closes.
    /// `hang == true`: process ignores stdin and runs until killed.
    fn hang_or_echo_command(hang: bool) -> Command {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("powershell");
            if hang {
                cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
            } else {
                // Drain stdin until EOF, then exit.
                cmd.args([
                    "-NoProfile",
                    "-Command",
                    "$in = [Console]::OpenStandardInput(); $buf = New-Object byte[] 4096; while (($n = $in.Read($buf,0,4096)) -gt 0) {}",
                ]);
            }
            cmd
        }
        #[cfg(unix)]
        {
            if hang {
                let mut cmd = Command::new("sleep");
                cmd.arg("60");
                cmd
            } else {
                Command::new("cat")
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = hang;
            panic!("unsupported platform for shutdown test helper");
        }
    }

    fn process_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let output = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .output();
            match output {
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    text.contains(&pid.to_string())
                }
                Err(_) => false,
            }
        }
        #[cfg(unix)]
        {
            let status = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status();
            matches!(status, Ok(s) if s.success())
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
            false
        }
    }
}
