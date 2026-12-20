use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Safe launch request crossing the agent ↔ Linux FFI boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxLaunchRequest {
    pub executable: PathBuf,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub home_read: Vec<PathBuf>,
    pub home_write: Vec<PathBuf>,
    pub runtime_read_roots: Vec<PathBuf>,
    #[serde(with = "duration_millis")]
    pub deadline: Duration,
    pub max_output_chars: usize,
    pub allow_children: bool,
    /// Active-process hint applied with `RLIMIT_NPROC` when children are allowed.
    #[serde(default = "default_max_processes")]
    pub max_processes: u32,
}

fn default_max_processes() -> u32 {
    32
}

/// Write grants that exist on the host. A path the agent has not created yet
/// (a memory file, for example) must not fail sandbox setup: bind-mounting it
/// canonicalizes the path and errors when the file is absent.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn existing_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| path.exists()).cloned().collect()
}

/// Safe launch result returned to the agent facade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLaunchResult {
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

#[cfg(test)]
mod tests {
    use super::existing_paths;

    #[test]
    fn missing_write_grant_is_not_mounted() {
        let dir = std::env::temp_dir().join(format!("kbshff-sandbox-grant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp grant dir");
        let present = dir.join("out");
        std::fs::create_dir_all(&present).expect("present grant");
        let missing = dir.join("coder_memory.md");
        let grants = existing_paths(&[present.clone(), missing]);
        assert_eq!(grants, vec![present]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

mod duration_millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(deadline: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let millis = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX);
        serializer.serialize_u64(millis)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let ms = u64::deserialize(deserializer)?;
        Ok(Duration::from_millis(ms))
    }
}
