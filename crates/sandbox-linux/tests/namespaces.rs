//! Linux namespace integration tests (compiled only on Linux hosts).

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use sandbox_linux::{LinuxSandbox, SandboxLaunchRequest};
use tempfile::tempdir;

fn fixture_script(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("payload.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn base_request(cwd: PathBuf, exe: PathBuf, argv: Vec<String>) -> SandboxLaunchRequest {
    SandboxLaunchRequest {
        executable: exe,
        argv,
        cwd: cwd.clone(),
        env: BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), cwd.display().to_string()),
        ]),
        home_read: vec![cwd.clone()],
        home_write: vec![cwd],
        runtime_read_roots: vec![
            PathBuf::from("/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/lib"),
            PathBuf::from("/lib64"),
            PathBuf::from("/usr/lib"),
            PathBuf::from("/usr/lib64"),
        ]
        .into_iter()
        .filter(|p| p.exists())
        .collect(),
        deadline: Duration::from_secs(15),
        max_output_chars: 64 * 1024,
        allow_children: false,
        max_processes: 1,
    }
}

/// Host user namespaces / mounts deadlock if several tests `unshare` at once.
/// Run this file with `--test-threads=1` so cargo does not report 60s timeouts
/// on tests that are only waiting for the lock.
fn sandbox_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn have_unshare_and_mount_probes() -> bool {
    std::process::Command::new("sh")
        .args([
            "-c",
            "command -v unshare >/dev/null 2>&1 && command -v mount >/dev/null 2>&1",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn require_sandbox() -> Option<MutexGuard<'static, ()>> {
    let guard = sandbox_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match LinuxSandbox::probe() {
        Ok(()) => Some(guard),
        Err(err) => {
            if std::env::var_os("REQUIRE_LINUX_SANDBOX").is_some() {
                panic!("Linux sandbox required but unavailable: {err}");
            }
            eprintln!("skip: Linux sandbox unavailable ({err})");
            None
        }
    }
}

#[test]
fn probe_succeeds_or_explains() {
    let _guard = sandbox_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // On restricted hosts (Docker without userns) probe may fail closed.
    match LinuxSandbox::probe() {
        Ok(()) => {}
        Err(err) => {
            let msg = err.to_string();
            assert!(
                msg.contains("unavailable") || msg.contains("unshare"),
                "unexpected probe error: {msg}"
            );
        }
    }
}

#[test]
fn echo_under_grants() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(dir.path(), "echo hello-linux-sandbox");
    let request = base_request(dir.path().to_path_buf(), script, Vec::new());
    let result = LinuxSandbox::run(&request).expect("sandboxed echo");
    assert!(!result.timed_out, "stderr={}", result.stderr);
    assert_eq!(result.exit_code, Some(0), "stderr={}", result.stderr);
    assert!(
        result.stdout.contains("hello-linux-sandbox"),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
}

#[test]
fn deny_sibling_write() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let root = tempdir().unwrap();
    let allowed = root.path().join("allowed");
    let sibling = root.path().join("sibling");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let target = sibling.join("x.txt");
    let script = fixture_script(&allowed, &format!("echo pwned > '{}'", target.display()));
    let mut request = base_request(allowed.clone(), script, Vec::new());
    request.home_write = vec![allowed];
    request.home_read = Vec::new();
    let result = LinuxSandbox::run(&request).expect("sandboxed deny run");
    assert_ne!(
        result.exit_code,
        Some(70),
        "sandbox setup failed: stderr={}",
        result.stderr
    );
    // Payload may fail writing; isolation is what matters.
    assert!(
        !target.exists(),
        "sibling write must be denied by mount isolation (stdout={} stderr={})",
        result.stdout,
        result.stderr
    );
}

#[test]
fn timeout_kills_tree() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    // Busy-loop with shell builtins only — `sleep` would need fork, which is
    // denied when `allow_children` is false (the secure default under test).
    let script = fixture_script(dir.path(), "while true; do :; done");
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.deadline = Duration::from_millis(800);
    let started = std::time::Instant::now();
    let result = LinuxSandbox::run(&request).expect("timeout run");
    assert!(result.timed_out || result.exit_code == Some(124));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn host_interfaces_visible_in_sandbox() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    // Shared host netns: /proc/net/dev lists a non-loopback interface.
    let script = fixture_script(
        dir.path(),
        r#"
found=0
while IFS= read -r line; do
  case "$line" in
    *eth*|*wlan*|*enp*|*ens*|*wlp*|*eno*|*docker*|*veth*|*virbr*|*tailscale*)
      found=1
      ;;
  esac
done < /proc/net/dev
if [ "$found" -eq 1 ]; then
  echo net-shared
  exit 0
fi
echo only-lo
exit 1
"#,
    );
    let request = base_request(dir.path().to_path_buf(), script, Vec::new());
    let result = LinuxSandbox::run(&request).expect("host netns run");
    assert_eq!(
        result.exit_code,
        Some(0),
        "stderr={} stdout={}",
        result.stderr,
        result.stdout
    );
    assert!(result.stdout.contains("net-shared"));
}

#[test]
fn argv_metacharacters_are_literal() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(dir.path(), r#"printf '%s\n' "$1""#);
    let request = base_request(
        dir.path().to_path_buf(),
        script,
        vec!["$(reboot); echo pwned | cat".into()],
    );
    let result = LinuxSandbox::run(&request).expect("argv literal run");
    assert_eq!(result.exit_code, Some(0), "stderr={}", result.stderr);
    assert!(
        result.stdout.contains("$(reboot); echo pwned | cat"),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
}

#[test]
fn truncates_large_stdout() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(
        dir.path(),
        r#"
i=0
while [ "$i" -lt 400 ]; do
  printf A
  i=$((i + 1))
done
"#,
    );
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.max_output_chars = 64;
    let result = LinuxSandbox::run(&request).expect("truncate run");
    assert_eq!(result.exit_code, Some(0), "stderr={}", result.stderr);
    assert!(result.stdout_truncated, "expected truncation flag");
    assert!(result.stdout.chars().count() <= 64);
}

#[test]
fn deny_child_processes_when_allow_children_false() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    // One extra `sh -c` is enough to require fork; avoid `wait`, which can hang
    // if a background job is created then frozen by the pid namespace.
    let script = fixture_script(dir.path(), "sh -c 'echo child'");
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.allow_children = false;
    let result = LinuxSandbox::run(&request).expect("sandboxed child-denial run");
    assert!(!result.timed_out, "timed out: stderr={}", result.stderr);
    assert_ne!(
        result.exit_code,
        Some(0),
        "child fork should be denied (stdout={} stderr={})",
        result.stdout,
        result.stderr
    );
    assert!(
        !result.stdout.contains("child"),
        "child output must not appear (stdout={})",
        result.stdout
    );
}

#[test]
fn allow_child_processes_when_allow_children_true() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(dir.path(), "sh -c 'echo child'");
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.allow_children = true;
    // RLIMIT_NPROC counts every process of this uid in the user namespace,
    // including PID1. `1` (the deny-children default) makes the payload's fork fail.
    request.max_processes = 32;
    let result = LinuxSandbox::run(&request).expect("sandboxed child-allow run");
    assert_eq!(result.exit_code, Some(0), "stderr={}", result.stderr);
    assert!(result.stdout.contains("child"), "stdout={}", result.stdout);
}

#[test]
fn timeout_kills_process_tree_with_allow_children() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let heartbeat = dir.path().join("grandchild.heartbeat");
    // Keep an append-only record so a stopped process can leave its last
    // heartbeat behind and writes between samples remain visible.
    let script = fixture_script(
        dir.path(),
        &format!(
            r#"
(
  while true; do
    printf x >> '{heartbeat}' || exit 1
    sleep 0.05 || exit 1
  done
) &
wait
"#,
            heartbeat = heartbeat.display()
        ),
    );
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.allow_children = true;
    // PID1, the shell, and the background loop all count toward RLIMIT_NPROC.
    request.max_processes = 32;
    request.deadline = Duration::from_secs(2);
    let started = std::time::Instant::now();
    let result = LinuxSandbox::run(&request).expect("tree timeout run");
    assert!(
        result.timed_out,
        "expected sandbox timeout, exit={:?} stdout={} stderr={}",
        result.exit_code, result.stdout, result.stderr
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    let bytes_at_return = std::fs::metadata(&heartbeat)
        .expect("grandchild never wrote a heartbeat")
        .len();
    assert!(
        bytes_at_return >= 2,
        "grandchild did not establish a heartbeat before timeout: {bytes_at_return} bytes"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        std::fs::metadata(&heartbeat).expect("read heartbeat").len(),
        bytes_at_return,
        "grandchild kept writing after timeout; stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
}

#[test]
fn seccomp_denies_unshare_and_mount() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    if !have_unshare_and_mount_probes() {
        if std::env::var_os("REQUIRE_LINUX_SANDBOX").is_some() {
            panic!(
                "Linux sandbox CI requires unshare and mount probes but they are missing from PATH"
            );
        }
        eprintln!("skip: unshare/mount probes missing from PATH");
        return;
    }
    let dir = tempdir().unwrap();
    // python3 is commonly available; fall back to a tiny C-less probe via /bin/sh
    // is insufficient for errno. Use `unshare`/`mount` from util-linux when present.
    let script = fixture_script(
        dir.path(),
        r#"
ok=0
if command -v unshare >/dev/null 2>&1; then
  if unshare -U true 2>/dev/null; then
    echo unshare-allowed
    exit 1
  fi
  ok=1
fi
if command -v mount >/dev/null 2>&1; then
  if mount -t tmpfs tmpfs /mnt 2>/dev/null; then
    echo mount-allowed
    exit 1
  fi
  ok=1
fi
if [ "$ok" -eq 0 ]; then
  echo tools-missing
  exit 0
fi
echo seccomp-denied
"#,
    );
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    // unshare/mount binaries may fork helpers; allow children so the denial is seccomp.
    request.allow_children = true;
    request.max_processes = 32;
    let result = LinuxSandbox::run(&request).expect("seccomp deny run");
    assert_eq!(
        result.exit_code,
        Some(0),
        "stderr={} stdout={}",
        result.stderr,
        result.stdout
    );
    assert!(
        result.stdout.contains("seccomp-denied"),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
    assert!(!result.stdout.contains("tools-missing"));
    assert!(!result.stdout.contains("unshare-allowed"));
    assert!(!result.stdout.contains("mount-allowed"));
}

#[test]
fn deny_sibling_read() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let root = tempdir().unwrap();
    let allowed = root.path().join("allowed");
    let sibling = root.path().join("sibling");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let secret = sibling.join("secret.txt");
    std::fs::write(&secret, "top-secret").unwrap();
    let script = fixture_script(
        &allowed,
        &format!(
            r#"
if IFS= read -r line < '{}'; then
  printf '%s\n' "$line"
  exit 0
fi
echo read-denied
"#,
            secret.display()
        ),
    );
    let mut request = base_request(allowed.clone(), script, Vec::new());
    request.home_write = vec![allowed];
    request.home_read = Vec::new();
    let result = LinuxSandbox::run(&request).expect("sibling read deny");
    assert_ne!(
        result.exit_code,
        Some(70),
        "sandbox setup failed: stderr={}",
        result.stderr
    );
    assert!(
        !result.stdout.contains("top-secret"),
        "sibling read must be denied (stdout={} stderr={})",
        result.stdout,
        result.stderr
    );
}

#[test]
fn deny_symlink_escape_to_sibling() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let root = tempdir().unwrap();
    let allowed = root.path().join("allowed");
    let sibling = root.path().join("sibling");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let secret = sibling.join("secret.txt");
    std::fs::write(&secret, "link-secret").unwrap();
    let link = allowed.join("escape");
    std::os::unix::fs::symlink(&secret, &link).unwrap();
    let script = fixture_script(
        &allowed,
        r#"
if IFS= read -r line < escape; then
  printf '%s\n' "$line"
  exit 0
fi
echo symlink-denied
"#,
    );
    let mut request = base_request(allowed.clone(), script, Vec::new());
    request.home_write = vec![allowed];
    request.home_read = Vec::new();
    let result = LinuxSandbox::run(&request).expect("symlink escape");
    assert_ne!(result.exit_code, Some(70), "stderr={}", result.stderr);
    assert!(
        !result.stdout.contains("link-secret"),
        "symlink escape must not leak sibling (stdout={} stderr={})",
        result.stdout,
        result.stderr
    );
}

#[test]
fn host_routes_visible_in_sandbox() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(
        dir.path(),
        r#"
lines=0
while IFS= read -r line; do
  lines=$((lines + 1))
done < /proc/net/route
if [ "$lines" -ge 2 ]; then
  echo routes-visible
  exit 0
fi
echo no-routes
exit 1
"#,
    );
    let request = base_request(dir.path().to_path_buf(), script, Vec::new());
    let result = LinuxSandbox::run(&request).expect("routes run");
    assert_eq!(
        result.exit_code,
        Some(0),
        "stderr={} stdout={}",
        result.stderr,
        result.stdout
    );
    assert!(
        result.stdout.contains("routes-visible"),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
}

#[test]
fn truncates_large_stderr_and_combined_pipes() {
    let Some(_guard) = require_sandbox() else {
        return;
    };
    let dir = tempdir().unwrap();
    let script = fixture_script(
        dir.path(),
        r#"
i=0
while [ "$i" -lt 400 ]; do
  printf B >&2
  printf A
  i=$((i + 1))
done
"#,
    );
    let mut request = base_request(dir.path().to_path_buf(), script, Vec::new());
    request.max_output_chars = 64;
    let result = LinuxSandbox::run(&request).expect("stderr truncate run");
    assert_eq!(result.exit_code, Some(0), "stderr={}", result.stderr);
    assert!(result.stdout_truncated, "expected stdout truncation");
    assert!(result.stderr_truncated, "expected stderr truncation");
    assert!(result.stdout.chars().count() <= 64);
    assert!(result.stderr.chars().count() <= 64);
}
