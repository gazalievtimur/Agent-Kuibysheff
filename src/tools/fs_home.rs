use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::task;

use crate::access::paths::{display_relative, is_within_root, relative_components};
use crate::access::{HomeFsPolicy, PathOperation, ProgramAlias};
use crate::agent::RunCancel;
use crate::sandbox::{
    absolute_home_grants, build_sandbox_env, SandboxError, SandboxOutput, SandboxRunner,
    SandboxSpec,
};
use crate::tools::read_window::read_char_window;
use crate::tools::HomeFsError;

/// Default `home.read` character window. Keep this at or below what
/// `MODEL_TOOL_RESULT_MAX_CHARS` in `agent::loop::engine` can show the model
/// (including JSON wrapper); otherwise the model may miss content near the
/// end of a default window.
const DEFAULT_MAX_CHARS: usize = 50_000;
const MAX_READ_CHARS: usize = 200_000;
const DEFAULT_RUN_TIMEOUT_MS: u64 = 30_000;

pub struct HomeFs {
    root: PathBuf,
    policy: HomeFsPolicy,
    sandbox: Arc<SandboxRunner>,
    run_cancel: RunCancel,
}

impl HomeFs {
    /// Creates a sandboxed filesystem rooted at `root` with the given path/run policy.
    ///
    /// Also creates grant directories under `root` (`in`/`out` for legacy policy; each non-root
    /// grant under strict `read` ∪ `write`).
    ///
    /// When `policy.programs` is non-empty, `sandbox` must successfully [`SandboxRunner::probe`];
    /// production runners without a native backend fail closed at construction.
    ///
    /// # Errors
    ///
    /// Returns [`HomeFsError`] if the directory cannot be created, is not a directory, or the
    /// sandbox required for configured programs is unavailable.
    pub async fn new(
        root: &Path,
        policy: HomeFsPolicy,
        sandbox: Arc<SandboxRunner>,
        run_cancel: RunCancel,
    ) -> Result<Self, HomeFsError> {
        fs::create_dir_all(root)
            .await
            .map_err(|error| home_io("create_dir_all", root, error))?;
        let root = fs::canonicalize(root)
            .await
            .map_err(|error| home_io("canonicalize", root, error))?;
        if !fs::metadata(&root)
            .await
            .map_err(|error| home_io("metadata", &root, error))?
            .is_dir()
        {
            return Err(HomeFsError::PathDenied {
                path: root.display().to_string(),
                error: "home is not a directory".to_string(),
            });
        }
        ensure_grant_dirs(&root, &policy).await?;
        if !policy.programs.is_empty() {
            let probe_sandbox = Arc::clone(&sandbox);
            tokio::task::spawn_blocking(move || probe_sandbox.probe())
                .await
                .map_err(|error| map_spawn_blocking_join_error("", error))?
                .map_err(map_sandbox_error)?;
        }
        Ok(Self {
            root,
            policy,
            sandbox,
            run_cancel,
        })
    }

    /// Dispatches a home filesystem tool call.
    ///
    /// # Errors
    ///
    /// Returns [`HomeFsError`] for invalid arguments, paths, or I/O failures.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<Value, HomeFsError> {
        match tool {
            "list" => {
                let args: ListArgs = decode_args(tool, arguments)?;
                self.list(Path::new(&args.path)).await
            }
            "read" => {
                let args: ReadArgs = decode_args(tool, arguments)?;
                self.read(Path::new(&args.path), args.offset, args.max_chars)
                    .await
            }
            "write" => {
                let args: WriteArgs = decode_args(tool, arguments)?;
                self.write(Path::new(&args.path), &args.content, args.mode)
                    .await
            }
            "run" => {
                let args: RunArgs = decode_args(tool, arguments)?;
                self.run(args.program, args.args, args.timeout_ms).await
            }
            _ => Err(HomeFsError::UnknownTool {
                tool: tool.to_string(),
            }),
        }
    }

    async fn list(&self, relative: &Path) -> Result<Value, HomeFsError> {
        self.policy
            .read
            .allows_relative(relative, PathOperation::Read)
            .map_err(|reason| invalid_path(relative, reason))?;
        let path = self.resolve_existing(relative, PathOperation::Read).await?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|error| home_io("metadata", &path, error))?;
        if !metadata.is_dir() {
            return Err(HomeFsError::PathDenied {
                path: relative.display().to_string(),
                error: "path is not a directory".to_string(),
            });
        }

        let mut reader = fs::read_dir(&path)
            .await
            .map_err(|error| home_io("read_dir", &path, error))?;
        let mut entries = Vec::with_capacity(32);
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|error| home_io("read_dir", &path, error))?
        {
            let file_type = entry
                .file_type()
                .await
                .map_err(|error| home_io("file_type", &entry.path(), error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = if file_type.is_dir() {
                "directory"
            } else if file_type.is_file() {
                "file"
            } else if file_type.is_symlink() {
                "symlink"
            } else {
                "other"
            };
            entries.push((name, kind));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|(name, kind)| json!({ "name": name, "kind": kind }))
            .collect();

        Ok(json!({
            "path": display_relative(relative),
            "entries": entries
        }))
    }

    async fn read(
        &self,
        relative: &Path,
        offset: Option<usize>,
        max_chars: Option<usize>,
    ) -> Result<Value, HomeFsError> {
        self.policy
            .read
            .allows_relative(relative, PathOperation::Read)
            .map_err(|reason| invalid_path(relative, reason))?;
        let path = self.resolve_existing(relative, PathOperation::Read).await?;
        let offset = offset.unwrap_or(0);
        let max_chars = max_chars
            .unwrap_or(DEFAULT_MAX_CHARS)
            .clamp(1, MAX_READ_CHARS);
        let path_display = path.display().to_string();
        let window = task::spawn_blocking(move || read_char_window(&path, offset, max_chars))
            .await
            .map_err(|error| map_spawn_blocking_join_error(&path_display, error))?
            .map_err(|error| home_io("read_char_window", Path::new(&path_display), error))?;

        Ok(json!({
            "path": display_relative(relative),
            "content": window.content,
            "offset": window.offset,
            "chars_returned": window.chars_returned,
            "truncated": window.truncated,
            "next_offset": window.next_offset,
        }))
    }

    async fn write(
        &self,
        relative: &Path,
        content: &str,
        mode: WriteMode,
    ) -> Result<Value, HomeFsError> {
        self.policy
            .write
            .allows_relative(relative, PathOperation::Write)
            .map_err(|reason| invalid_path(relative, reason))?;
        relative_components(relative).map_err(|reason| invalid_path(relative, reason))?;
        let file_name = relative
            .file_name()
            .ok_or_else(|| invalid_path(relative, "path must name a file"))?;
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let parent = self.ensure_directories(parent).await?;
        let destination = parent.join(file_name);

        if fs::symlink_metadata(&destination).await.is_ok() {
            let canonical = fs::canonicalize(&destination)
                .await
                .map_err(|error| home_io("canonicalize", &destination, error))?;
            self.ensure_within_home(&canonical, relative)?;
            self.ensure_grant_for_canonical(&canonical, PathOperation::Write, relative)?;
            if fs::metadata(&canonical)
                .await
                .map_err(|error| home_io("metadata", &canonical, error))?
                .is_dir()
            {
                return Err(invalid_path(relative, "path is a directory"));
            }
        }

        match mode {
            WriteMode::Create => {
                fs::write(&destination, content)
                    .await
                    .map_err(|error| home_io("write", &destination, error))?;
            }
            WriteMode::Append => {
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&destination)
                    .await
                    .map_err(|error| home_io("open", &destination, error))?;
                file.write_all(content.as_bytes())
                    .await
                    .map_err(|error| home_io("write", &destination, error))?;
            }
        }
        Ok(json!({
            "path": display_relative(relative),
            "bytes_written": content.len(),
            "mode": mode.as_str(),
        }))
    }

    async fn run(
        &self,
        program: String,
        args: Vec<String>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, HomeFsError> {
        if program.trim().is_empty() {
            return Err(HomeFsError::InvalidArguments {
                error: "`program` must not be empty".to_string(),
            });
        }

        let alias = ProgramAlias::parse(&program)
            .map_err(|reason| HomeFsError::InvalidArguments { error: reason })?;
        let program_policy =
            self.policy
                .programs
                .get(&alias)
                .ok_or_else(|| HomeFsError::ProgramDenied {
                    program: alias.to_string(),
                    reason: "not configured in access policy".to_string(),
                })?;
        if executable_is_current_process(program_policy.executable.as_path()) {
            return Err(HomeFsError::ProgramDenied {
                program: alias.to_string(),
                reason: "refusing to run the agent executable that is serving this process"
                    .to_string(),
            });
        }

        if args.len() > self.policy.max_args {
            return Err(HomeFsError::InvalidArguments {
                error: format!(
                    "`args` length {} exceeds access.run.max_args {}",
                    args.len(),
                    self.policy.max_args
                ),
            });
        }
        let mut total_arg_chars = 0usize;
        for arg in &args {
            if arg.contains('\0') {
                return Err(HomeFsError::InvalidArguments {
                    error: "`args` must not contain NUL bytes".to_string(),
                });
            }
            total_arg_chars = total_arg_chars.saturating_add(arg.chars().count());
            if total_arg_chars > self.policy.max_arg_chars {
                return Err(HomeFsError::InvalidArguments {
                    error: format!(
                        "`args` exceed access.run.max_arg_chars {}",
                        self.policy.max_arg_chars
                    ),
                });
            }
        }

        let timeout_ms = timeout_ms
            .unwrap_or(DEFAULT_RUN_TIMEOUT_MS)
            .clamp(1, self.policy.max_timeout_ms);
        // Align sandbox kill timer with remaining run wall-clock budget when armed.
        let timeout_ms = match self.run_cancel.remaining() {
            Some(remaining) => {
                let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                timeout_ms.min(remaining_ms.max(1))
            }
            None => timeout_ms,
        };

        let env = build_sandbox_env(
            &self.root,
            &program_policy.inherit_env,
            program_policy.executable.as_path(),
        );
        tracing::info!(
            capability = "home.run",
            alias = %alias,
            timeout_ms,
            "home.run dispatching to sandbox"
        );
        let spec = SandboxSpec {
            alias,
            executable: program_policy.executable.as_path().to_path_buf(),
            argv: args,
            cwd: self.root.clone(),
            env,
            home_read: absolute_home_grants(&self.root, &self.policy.read),
            home_write: absolute_home_grants(&self.root, &self.policy.write),
            runtime_read_roots: program_policy.runtime_read_roots.clone(),
            deadline: Duration::from_millis(timeout_ms),
            max_output_chars: self.policy.max_output_chars,
            allow_children: program_policy.allow_children,
            max_processes: self.policy.max_processes,
        };

        let output = self.sandbox.run(spec).await.map_err(map_sandbox_error)?;
        Ok(sandbox_output_json(&output))
    }

    async fn resolve_existing(
        &self,
        relative: &Path,
        operation: PathOperation,
    ) -> Result<PathBuf, HomeFsError> {
        relative_components(relative).map_err(|reason| invalid_path(relative, reason))?;
        let candidate = self.root.join(relative);
        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|error| home_io("canonicalize", &candidate, error))?;
        self.ensure_within_home(&canonical, relative)?;
        self.ensure_grant_for_canonical(&canonical, operation, relative)?;
        Ok(canonical)
    }

    async fn ensure_directories(&self, relative: &Path) -> Result<PathBuf, HomeFsError> {
        relative_components(relative).map_err(|reason| invalid_path(relative, reason))?;
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            let next = current.join(part);
            match fs::symlink_metadata(&next).await {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(invalid_path(
                            relative,
                            "symlink parent components are not allowed",
                        ));
                    }
                    let canonical = fs::canonicalize(&next)
                        .await
                        .map_err(|error| home_io("canonicalize", &next, error))?;
                    self.ensure_within_home(&canonical, relative)?;
                    if !fs::metadata(&canonical)
                        .await
                        .map_err(|error| home_io("metadata", &canonical, error))?
                        .is_dir()
                    {
                        return Err(invalid_path(
                            relative,
                            "parent component is not a directory",
                        ));
                    }
                    current = canonical;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Creating under write grant: the final file path was already checked;
                    // intermediate dirs must remain inside home.
                    fs::create_dir(&next)
                        .await
                        .map_err(|error| home_io("create_dir", &next, error))?;
                    current = fs::canonicalize(&next)
                        .await
                        .map_err(|error| home_io("canonicalize", &next, error))?;
                    self.ensure_within_home(&current, relative)?;
                }
                Err(error) => return Err(home_io("symlink_metadata", &next, error)),
            }
        }
        Ok(current)
    }

    fn ensure_within_home(&self, canonical: &Path, requested: &Path) -> Result<(), HomeFsError> {
        if crate::access::is_denied_protected_path(None, canonical) {
            return Err(invalid_path(
                requested,
                crate::access::PROTECTED_DENY_REASON,
            ));
        }
        if is_within_root(&self.root, canonical) {
            Ok(())
        } else {
            Err(invalid_path(requested, "path resolves outside home"))
        }
    }

    fn ensure_grant_for_canonical(
        &self,
        canonical: &Path,
        operation: PathOperation,
        requested: &Path,
    ) -> Result<(), HomeFsError> {
        let relative = canonical
            .strip_prefix(&self.root)
            .map_err(|_| invalid_path(requested, "path resolves outside home"))?;
        let scope = match operation {
            PathOperation::Read | PathOperation::Execute => &self.policy.read,
            PathOperation::Write => &self.policy.write,
        };
        scope
            .allows_relative(relative, operation)
            .map_err(|reason| invalid_path(requested, reason))
    }
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default = "default_list_path")]
    path: String,
}

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    max_chars: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum WriteMode {
    #[default]
    Create,
    Append,
}

impl WriteMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Append => "append",
        }
    }
}

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    mode: WriteMode,
}

#[derive(Deserialize)]
struct RunArgs {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    timeout_ms: Option<u64>,
}

fn default_list_path() -> String {
    ".".to_string()
}

fn sandbox_output_json(output: &SandboxOutput) -> Value {
    json!({
        "stdout": output.stdout,
        "stderr": output.stderr,
        "stdout_truncated": output.stdout_truncated,
        "stderr_truncated": output.stderr_truncated,
        "exit_code": output.exit_code,
        "timed_out": output.timed_out
    })
}

fn map_sandbox_error(error: SandboxError) -> HomeFsError {
    match error {
        SandboxError::Unavailable { reason } => HomeFsError::SandboxUnavailable { reason },
        SandboxError::PolicyDenied { reason } => HomeFsError::ProgramDenied {
            program: "home.run".to_string(),
            reason,
        },
        other => HomeFsError::Sandbox { source: other },
    }
}

fn decode_args<T: for<'de> Deserialize<'de>>(tool: &str, value: Value) -> Result<T, HomeFsError> {
    serde_json::from_value(value).map_err(|error| HomeFsError::InvalidArguments {
        error: format!("home.{tool}: {error}"),
    })
}

fn invalid_path(path: &Path, error: impl Into<String>) -> HomeFsError {
    HomeFsError::PathDenied {
        path: path.display().to_string(),
        error: error.into(),
    }
}

fn home_io(operation: &str, path: &Path, error: std::io::Error) -> HomeFsError {
    HomeFsError::Io {
        operation: operation.to_string(),
        path: path.display().to_string(),
        source: error,
    }
}

/// Creates directories for home path grants so empty homes have a usable layout.
///
/// Strict policy: every non-root grant under `read` ∪ `write`. Legacy: only `in` and `out`.
async fn ensure_grant_dirs(root: &Path, policy: &HomeFsPolicy) -> Result<(), HomeFsError> {
    use std::collections::BTreeSet;

    let dirs: Vec<PathBuf> = if policy.read.is_legacy() || policy.write.is_legacy() {
        vec![PathBuf::from("in"), PathBuf::from("out")]
    } else {
        let mut seen = BTreeSet::new();
        for grant in policy.read.grants().iter().chain(policy.write.grants()) {
            if grant.components().is_empty() {
                continue;
            }
            // File grants (e.g. `coder_memory.md`) must not become directories —
            // create_dir_all would block later home.write of that path.
            let path = grant.as_path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains('.'))
            {
                continue;
            }
            seen.insert(path);
        }
        seen.into_iter().collect()
    };

    for rel in dirs {
        let path = root.join(&rel);
        fs::create_dir_all(&path)
            .await
            .map_err(|error| home_io("create_dir_all", &path, error))?;
    }
    Ok(())
}

fn executable_is_current_process(executable: &Path) -> bool {
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    let Ok(current) = std::fs::canonicalize(&current) else {
        return false;
    };
    let Ok(executable) = std::fs::canonicalize(executable) else {
        return false;
    };
    executable == current
}

fn map_spawn_blocking_join_error(path: &str, error: tokio::task::JoinError) -> HomeFsError {
    HomeFsError::Io {
        operation: "spawn_blocking".to_string(),
        path: path.to_string(),
        source: std::io::Error::other(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::paths::PathGrantScope;
    use crate::access::{CanonicalRoot, ProgramAlias, RelativeGrant, ResolvedProgramPolicy};
    use crate::agent::RunCancel;
    use crate::sandbox::{MockBackend, SandboxOutput, UnavailableBackend};
    use std::collections::BTreeMap;

    fn mock_sandbox() -> Arc<SandboxRunner> {
        Arc::new(SandboxRunner::with_backend(Arc::new(
            MockBackend::with_output(SandboxOutput {
                stdout: "hello-run\n".to_string(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                exit_code: Some(0),
                timed_out: false,
            }),
        )))
    }

    fn unavailable_sandbox() -> Arc<SandboxRunner> {
        Arc::new(SandboxRunner::with_backend(Arc::new(UnavailableBackend {
            reason: "test sandbox unavailable".to_string(),
        })))
    }

    fn legacy_home() -> HomeFsPolicy {
        HomeFsPolicy::legacy()
    }

    async fn python_program_policy(dir: &Path) -> HomeFsPolicy {
        let mut policy = HomeFsPolicy::legacy();
        let exe = dir.join("python-stub");
        fs::write(&exe, "stub").await.expect("exe");
        let executable = CanonicalRoot::canonicalize(&exe).expect("canonicalize exe");
        let mut programs = BTreeMap::new();
        programs.insert(
            ProgramAlias::parse("python").unwrap(),
            ResolvedProgramPolicy {
                alias: ProgramAlias::parse("python").unwrap(),
                executable,
                runtime_read_roots: Vec::new(),
                inherit_env: Vec::new(),
                allow_children: false,
            },
        );
        policy.programs = programs;
        policy
    }

    fn strict_home(read: &[&str], write: &[&str]) -> HomeFsPolicy {
        let mut policy = HomeFsPolicy::legacy();
        policy.read = PathGrantScope::strict(
            read.iter()
                .map(|g| RelativeGrant::parse(g).unwrap())
                .collect(),
        );
        policy.write = PathGrantScope::strict(
            write
                .iter()
                .map(|g| RelativeGrant::parse(g).unwrap())
                .collect(),
        );
        policy
    }

    #[tokio::test]
    async fn creates_strict_grant_dirs_on_new() {
        let dir = tempfile::tempdir().expect("temp dir");
        HomeFs::new(
            dir.path(),
            strict_home(&["in", "out"], &["out"]),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");
        assert!(dir.path().join("in").is_dir());
        assert!(dir.path().join("out").is_dir());
    }

    #[tokio::test]
    async fn creates_in_out_for_legacy_policy() {
        let dir = tempfile::tempdir().expect("temp dir");
        HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");
        assert!(dir.path().join("in").is_dir());
        assert!(dir.path().join("out").is_dir());
    }

    #[tokio::test]
    async fn writes_reads_and_lists_inside_home() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        home.call(
            "write",
            json!({"path": "out/src/main.rs", "content": "fn main() {}"}),
        )
        .await
        .expect("write");
        let read = home
            .call("read", json!({"path": "out/src/main.rs"}))
            .await
            .expect("read");
        assert_eq!(read["content"], "fn main() {}");
        assert_eq!(read["truncated"], false);
        assert_eq!(read["offset"], 0);

        let list = home
            .call("list", json!({"path": "out/src"}))
            .await
            .expect("list");
        assert_eq!(list["entries"][0]["name"], "main.rs");
    }

    #[tokio::test]
    async fn append_mode_extends_an_existing_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        home.call(
            "write",
            json!({"path": "out/a.bsl", "content": "Процедура Тест()\n", "mode": "create"}),
        )
        .await
        .expect("create");
        let appended = home
            .call(
                "write",
                json!({"path": "out/a.bsl", "content": "КонецПроцедуры\n", "mode": "append"}),
            )
            .await
            .expect("append");
        assert_eq!(appended["mode"], "append");
        let read = home
            .call("read", json!({"path": "out/a.bsl"}))
            .await
            .expect("read");
        assert_eq!(read["content"], "Процедура Тест()\nКонецПроцедуры\n");
    }

    #[tokio::test]
    async fn read_windows_large_file_without_reject() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        let content = format!("{}NEEDLE_HERE{}", "n".repeat(60_000), "t".repeat(50));
        home.call("write", json!({"path": "in/big.log", "content": content}))
            .await
            .expect("write");

        let first = home
            .call("read", json!({"path": "in/big.log", "max_chars": 50_000}))
            .await
            .expect("first");
        assert_eq!(first["truncated"], true);
        assert_eq!(first["next_offset"], 50_000);
        assert!(!first["content"].as_str().unwrap().contains("NEEDLE_HERE"));

        let second = home
            .call(
                "read",
                json!({"path": "in/big.log", "offset": 50_000, "max_chars": 50_000}),
            )
            .await
            .expect("second");
        assert!(second["content"].as_str().unwrap().contains("NEEDLE_HERE"));
        assert_eq!(second["truncated"], false);

        let oversized = "z".repeat(900_000);
        home.call(
            "write",
            json!({"path": "in/huge.log", "content": oversized}),
        )
        .await
        .expect("write huge");
        let window = home
            .call(
                "read",
                json!({"path": "in/huge.log", "offset": 0, "max_chars": 1000}),
            )
            .await
            .expect("oversized still readable");
        assert_eq!(window["chars_returned"], 1000);
        assert_eq!(window["truncated"], true);
    }

    #[tokio::test]
    async fn rejects_parent_traversal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        let error = home
            .call("write", json!({"path": "../outside.txt", "content": "no"}))
            .await
            .expect_err("must reject traversal");
        assert!(matches!(error, HomeFsError::PathDenied { .. }));
    }

    #[tokio::test]
    async fn rejects_sibling_prefix_outside_grant() {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::create_dir_all(dir.path().join("outside"))
            .await
            .expect("outside");
        fs::write(dir.path().join("outside/secret.txt"), "no")
            .await
            .expect("secret");
        let home = HomeFs::new(
            dir.path(),
            strict_home(&["out"], &["out"]),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        let error = home
            .call("read", json!({"path": "outside/secret.txt"}))
            .await
            .expect_err("sibling prefix");
        assert!(matches!(error, HomeFsError::PathDenied { .. }));
    }

    #[tokio::test]
    async fn allows_write_under_missing_target_when_grant_matches() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            strict_home(&["out"], &["out"]),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        home.call(
            "write",
            json!({"path": "out/new/file.txt", "content": "ok"}),
        )
        .await
        .expect("write missing target");
        assert_eq!(
            fs::read_to_string(dir.path().join("out/new/file.txt"))
                .await
                .expect("read"),
            "ok"
        );
    }

    #[tokio::test]
    async fn runs_command_via_sandbox_runner() {
        let dir = tempfile::tempdir().expect("temp dir");
        let policy = python_program_policy(dir.path()).await;

        let home = HomeFs::new(dir.path(), policy, mock_sandbox(), RunCancel::new())
            .await
            .expect("home");
        let result = home
            .call(
                "run",
                json!({
                    "program": "python",
                    "args": ["-c", "print(1)"],
                    "timeout_ms": 10_000
                }),
            )
            .await
            .expect("run");

        assert_eq!(result["timed_out"], false);
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("hello-run"),
            "stdout was: {}",
            result["stdout"]
        );
    }

    #[tokio::test]
    async fn refuses_programs_without_working_sandbox() {
        let dir = tempfile::tempdir().expect("temp dir");
        let policy = python_program_policy(dir.path()).await;

        let Err(err) =
            HomeFs::new(dir.path(), policy, unavailable_sandbox(), RunCancel::new()).await
        else {
            panic!("must require working sandbox");
        };
        assert!(matches!(err, HomeFsError::SandboxUnavailable { .. }));
    }

    #[tokio::test]
    async fn rejects_empty_program() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");

        let error = home
            .call("run", json!({"program": "  ", "args": []}))
            .await
            .expect_err("must reject empty program");
        assert!(matches!(error, HomeFsError::InvalidArguments { .. }));
    }

    #[tokio::test]
    async fn rejects_unknown_program_alias() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = HomeFs::new(
            dir.path(),
            legacy_home(),
            unavailable_sandbox(),
            RunCancel::new(),
        )
        .await
        .expect("home");
        let error = home
            .call("run", json!({"program": "python", "args": []}))
            .await
            .expect_err("unknown alias");
        assert!(matches!(error, HomeFsError::ProgramDenied { .. }));
    }

    #[tokio::test]
    async fn rejects_running_the_current_executable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let current = std::env::current_exe().expect("current exe");
        let mut policy = HomeFsPolicy::legacy();
        let executable = CanonicalRoot::canonicalize(&current).expect("canonicalize exe");
        let mut programs = BTreeMap::new();
        programs.insert(
            ProgramAlias::parse("kbshff").unwrap(),
            ResolvedProgramPolicy {
                alias: ProgramAlias::parse("kbshff").unwrap(),
                executable,
                runtime_read_roots: Vec::new(),
                inherit_env: Vec::new(),
                allow_children: false,
            },
        );
        policy.programs = programs;
        let home = HomeFs::new(dir.path(), policy, mock_sandbox(), RunCancel::new())
            .await
            .expect("home");
        let error = home
            .call("run", json!({"program": "kbshff", "args": ["config"]}))
            .await
            .expect_err("current exe");
        match error {
            HomeFsError::ProgramDenied { reason, .. } => {
                assert!(reason.contains("serving this process"), "{reason}");
            }
            other => panic!("expected ProgramDenied, got {other}"),
        }
    }

    #[tokio::test]
    async fn maps_spawn_blocking_join_failure_to_io_error() {
        let join_err = tokio::task::spawn_blocking(|| panic!("forced join failure"))
            .await
            .expect_err("panicking worker must produce JoinError");
        let error = map_spawn_blocking_join_error("out/file.txt", join_err);
        match error {
            HomeFsError::Io {
                operation,
                path,
                source,
            } => {
                assert_eq!(operation, "spawn_blocking");
                assert_eq!(path, "out/file.txt");
                assert!(
                    source.to_string().contains("forced join failure")
                        || source.to_string().contains("panic"),
                    "unexpected source: {source}"
                );
            }
            other => panic!("expected Io error, got {other}"),
        }
    }
}
