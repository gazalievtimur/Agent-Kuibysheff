//! Shared path normalization and grant checks (component-based, not string prefixes).

use std::path::{Component, Path, PathBuf};

use super::{
    default_workspace_skip_dirs, AccessMode, CanonicalRoot, PathOperation, ProgramAlias,
    RelativeGrant, ResolvedAccessPolicy, ResolvedProgramPolicy,
};

/// Whether a canonical path stays inside a canonical root (component/`strip_prefix` based).
#[must_use]
pub fn is_within_root(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

/// Relativizes `candidate` against `root` after both are expected to be canonical.
///
/// # Errors
///
/// Returns a reason when `candidate` escapes `root`.
pub fn strip_root<'a>(root: &Path, candidate: &'a Path) -> Result<&'a Path, String> {
    candidate.strip_prefix(root).map_err(|_| {
        format!(
            "path `{}` escapes root `{}`",
            candidate.display(),
            root.display()
        )
    })
}

/// Parses a relative path into normalized components (no `..`, no absolute).
///
/// # Errors
///
/// Returns a reason when the path is absolute or contains `..`.
pub fn relative_components(path: &Path) -> Result<Vec<String>, String> {
    if path.as_os_str().is_empty() || path == Path::new(".") {
        return Ok(Vec::new());
    }
    if path.is_absolute() {
        return Err(format!("path `{}` must be relative", path.display()));
    }

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.is_empty() {
                    return Err(format!(
                        "path `{}` contains an empty segment",
                        path.display()
                    ));
                }
                components.push(text.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("path `{}` must not contain `..`", path.display()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path `{}` must be relative", path.display()));
            }
        }
    }
    Ok(components)
}

/// Returns true when `relative` is covered by `grant` (exact prefix by components).
///
/// Empty grant components mean the root itself (covers everything under the root).
#[must_use]
pub fn grant_covers(grant: &RelativeGrant, relative: &[String]) -> bool {
    let grant_parts = grant.components();
    if grant_parts.is_empty() {
        return true;
    }
    if relative.len() < grant_parts.len() {
        return false;
    }
    relative[..grant_parts.len()] == *grant_parts
}

/// Returns true when any grant covers the relative components.
#[must_use]
pub fn any_grant_covers(grants: &[RelativeGrant], relative: &[String]) -> bool {
    grants.iter().any(|grant| grant_covers(grant, relative))
}

/// Filesystem grant scope for home or workspace tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathGrantScope {
    mode: AccessMode,
    grants: Vec<RelativeGrant>,
}

impl PathGrantScope {
    #[must_use]
    pub fn legacy() -> Self {
        Self {
            mode: AccessMode::Legacy,
            grants: Vec::new(),
        }
    }

    #[must_use]
    pub fn strict(grants: Vec<RelativeGrant>) -> Self {
        Self {
            mode: AccessMode::Strict,
            grants,
        }
    }

    #[must_use]
    pub fn deny_all() -> Self {
        Self::strict(Vec::new())
    }

    #[must_use]
    pub fn is_legacy(&self) -> bool {
        self.mode == AccessMode::Legacy
    }

    #[must_use]
    pub fn grants(&self) -> &[RelativeGrant] {
        &self.grants
    }

    /// Checks whether a relative path is allowed for `operation`.
    ///
    /// # Errors
    ///
    /// Returns a reason when the path is malformed or outside the grant set.
    pub fn allows_relative(&self, relative: &Path, operation: PathOperation) -> Result<(), String> {
        let components = relative_components(relative)?;
        if self.is_legacy() {
            return Ok(());
        }
        if any_grant_covers(&self.grants, &components) {
            Ok(())
        } else {
            Err(format!(
                "{operation} denied for `{}` by access policy",
                display_relative(relative)
            ))
        }
    }
}

/// Display a relative path; empty paths render as `"."`.
#[must_use]
pub(crate) fn display_relative(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        ".".to_string()
    } else {
        path.display().to_string()
    }
}

/// Home tool path + run program policy derived from [`ResolvedAccessPolicy`].
#[derive(Debug, Clone)]
pub struct HomeFsPolicy {
    pub read: PathGrantScope,
    pub write: PathGrantScope,
    pub programs: std::collections::BTreeMap<ProgramAlias, ResolvedProgramPolicy>,
    pub max_args: usize,
    pub max_arg_chars: usize,
    pub max_output_chars: usize,
    pub max_timeout_ms: u64,
    pub max_processes: u32,
}

impl HomeFsPolicy {
    #[must_use]
    pub fn from_access(policy: &ResolvedAccessPolicy) -> Self {
        if policy.is_legacy() {
            Self::legacy_defaults(policy)
        } else {
            Self {
                read: PathGrantScope::strict(policy.home_read().to_vec()),
                write: PathGrantScope::strict(policy.home_write().to_vec()),
                programs: policy.programs().clone(),
                max_args: policy.max_args(),
                max_arg_chars: policy.max_arg_chars(),
                max_output_chars: policy.max_output_chars(),
                max_timeout_ms: policy.max_timeout_ms(),
                max_processes: policy.max_processes(),
            }
        }
    }

    #[must_use]
    pub fn legacy() -> Self {
        Self::legacy_defaults(&ResolvedAccessPolicy::legacy())
    }

    fn legacy_defaults(policy: &ResolvedAccessPolicy) -> Self {
        Self {
            read: PathGrantScope::legacy(),
            write: PathGrantScope::legacy(),
            programs: policy.programs().clone(),
            max_args: policy.max_args(),
            max_arg_chars: policy.max_arg_chars(),
            max_output_chars: policy.max_output_chars(),
            max_timeout_ms: policy.max_timeout_ms(),
            max_processes: policy.max_processes(),
        }
    }
}

/// Workspace research-tool path policy.
#[derive(Debug, Clone)]
pub struct WorkspaceFsPolicy {
    pub read: PathGrantScope,
    /// Directory names skipped by workspace search.
    pub skip_dirs: Vec<String>,
}

impl WorkspaceFsPolicy {
    #[must_use]
    pub fn from_access(policy: &ResolvedAccessPolicy) -> Self {
        if policy.is_legacy() {
            return Self::legacy();
        }
        match policy.workspace() {
            Some(workspace) => Self {
                read: PathGrantScope::strict(workspace.read.clone()),
                skip_dirs: workspace.skip_dirs.clone(),
            },
            None => Self {
                read: PathGrantScope::deny_all(),
                skip_dirs: default_workspace_skip_dirs(),
            },
        }
    }

    #[must_use]
    pub fn legacy() -> Self {
        Self {
            read: PathGrantScope::legacy(),
            skip_dirs: default_workspace_skip_dirs(),
        }
    }

    /// Directory names skipped by workspace search.
    #[must_use]
    pub fn skip_dirs(&self) -> &[String] {
        &self.skip_dirs
    }
}

/// `--files` input root policy.
#[derive(Debug, Clone)]
pub struct InputFilesPolicy {
    unrestricted: bool,
    roots: Vec<PathBuf>,
}

impl InputFilesPolicy {
    #[must_use]
    pub fn from_access(policy: &ResolvedAccessPolicy) -> Self {
        if policy.is_legacy() {
            Self {
                unrestricted: true,
                roots: Vec::new(),
            }
        } else {
            Self {
                unrestricted: false,
                roots: policy
                    .input_roots()
                    .iter()
                    .map(|root| root.as_path().to_path_buf())
                    .collect(),
            }
        }
    }

    #[must_use]
    pub fn legacy() -> Self {
        Self {
            unrestricted: true,
            roots: Vec::new(),
        }
    }

    /// Strict mode limited to the given canonical roots.
    #[must_use]
    pub fn strict(roots: Vec<PathBuf>) -> Self {
        Self {
            unrestricted: false,
            roots,
        }
    }

    #[must_use]
    pub fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }

    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Ensures a canonical file path is inside at least one configured input root.
    ///
    /// # Errors
    ///
    /// Returns a reason when the file is outside all roots in strict mode.
    pub fn allows_canonical_file(&self, canonical: &Path) -> Result<(), String> {
        if crate::access::protected::is_denied_protected_path(None, canonical) {
            return Err(crate::access::PROTECTED_DENY_REASON.to_string());
        }
        if self.unrestricted {
            return Ok(());
        }
        if self
            .roots
            .iter()
            .any(|root| is_within_root(root, canonical))
        {
            Ok(())
        } else {
            Err(format!(
                "input file `{}` is outside configured `access.filesystem.input_roots`",
                canonical.display()
            ))
        }
    }
}

/// Resolves workspace host root for local tools.
///
/// Prefer configured `access.filesystem.workspace.root`, then `project_root`,
/// then the config file directory, and finally the process CWD.
#[must_use]
pub fn workspace_root_for_run(
    access: &ResolvedAccessPolicy,
    current_dir: &Path,
    project_root: Option<&Path>,
    config_dir: Option<&Path>,
) -> PathBuf {
    if let Some(workspace) = access.workspace() {
        return workspace.root.as_path().to_path_buf();
    }
    if let Some(root) = project_root {
        return root.to_path_buf();
    }
    if let Some(dir) = config_dir {
        return dir.to_path_buf();
    }
    current_dir.to_path_buf()
}

/// Helper used by tests and diagnostics.
#[must_use]
pub fn canonical_roots(roots: &[CanonicalRoot]) -> Vec<&Path> {
    roots.iter().map(CanonicalRoot::as_path).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{
        AccessPolicyConfig, AccessResolveInput, FilesystemPolicyConfig, ResolvedAccessPolicy,
        WorkspacePolicyConfig,
    };
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn sibling_prefix_out_does_not_match_outside() {
        let grant = RelativeGrant::parse("out").unwrap();
        assert!(grant_covers(&grant, &["out".to_string(), "a".to_string()]));
        assert!(!grant_covers(&grant, &["outside".to_string()]));
        assert!(!grant_covers(&grant, &["ou".to_string()]));
    }

    #[test]
    fn relative_components_reject_parent_and_absolute() {
        assert!(relative_components(Path::new("..")).is_err());
        assert!(relative_components(Path::new("a/../b")).is_err());
        #[cfg(windows)]
        assert!(relative_components(Path::new(r"C:\a")).is_err());
        #[cfg(unix)]
        assert!(relative_components(Path::new("/a")).is_err());
    }

    #[test]
    fn strict_scope_denies_ungranted_path() {
        let scope = PathGrantScope::strict(vec![RelativeGrant::parse("out").unwrap()]);
        assert!(scope
            .allows_relative(Path::new("out/x.txt"), PathOperation::Write)
            .is_ok());
        assert!(scope
            .allows_relative(Path::new("outside/x.txt"), PathOperation::Write)
            .is_err());
    }

    #[test]
    fn workspace_root_prefers_project_then_config_dir() {
        let access = ResolvedAccessPolicy::legacy();
        let cwd = Path::new("/launch");
        let project = Path::new("/project");
        let config_dir = Path::new("/config-dir");

        assert_eq!(
            workspace_root_for_run(&access, cwd, Some(project), Some(config_dir)),
            project
        );
        assert_eq!(
            workspace_root_for_run(&access, cwd, None, Some(config_dir)),
            config_dir
        );
        assert_eq!(workspace_root_for_run(&access, cwd, None, None), cwd);
    }

    #[test]
    fn workspace_fs_policy_legacy_uses_default_skip_dirs() {
        let policy = WorkspaceFsPolicy::legacy();
        assert_eq!(
            policy.skip_dirs(),
            [
                ".git",
                "node_modules",
                "target",
                "logs",
                ".cursor",
                ".code-index"
            ]
        );
        assert_eq!(
            WorkspaceFsPolicy::from_access(&ResolvedAccessPolicy::legacy()).skip_dirs(),
            policy.skip_dirs()
        );
    }

    #[test]
    fn workspace_fs_policy_without_workspace_uses_default_skip_dirs() {
        let access = ResolvedAccessPolicy::try_from(crate::access::AccessResolveInput {
            access: Some(&AccessPolicyConfig::default()),
            config_dir: Path::new("."),
        })
        .expect("strict defaults");
        let policy = WorkspaceFsPolicy::from_access(&access);
        assert_eq!(
            policy.skip_dirs(),
            [
                ".git",
                "node_modules",
                "target",
                "logs",
                ".cursor",
                ".code-index"
            ]
        );
    }

    #[test]
    fn workspace_fs_policy_from_access_copies_configured_skip_dirs() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("workspace")).expect("workspace");
        let access = AccessPolicyConfig {
            filesystem: FilesystemPolicyConfig {
                workspace: Some(WorkspacePolicyConfig {
                    root: dir.path().join("workspace"),
                    read: vec!["src".to_string()],
                    skip_dirs: Some(vec!["vendor".to_string()]),
                }),
                ..FilesystemPolicyConfig::default()
            },
            ..AccessPolicyConfig::default()
        };
        let resolved = ResolvedAccessPolicy::try_from(AccessResolveInput {
            access: Some(&access),
            config_dir: dir.path(),
        })
        .expect("resolve");

        let policy = WorkspaceFsPolicy::from_access(&resolved);
        assert_eq!(policy.skip_dirs(), ["vendor"]);
    }
}
