//! A2A startup rejects unsafe configuration before loading an agent profile.

use std::time::Duration;
use tokio::process::Command;

#[tokio::test]
async fn a2a_external_without_token_exits_nonzero() {
    let project = tempfile::tempdir().unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(env!("CARGO_BIN_EXE_kbshff"))
            .args(["a2a", "--project-root"])
            .arg(project.path())
            .args(["--agent", "missing", "--bind", "0.0.0.0:0"])
            .current_dir(project.path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("startup must terminate")
    .expect("spawn kbshff");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("non-loopback"), "{stderr}");
    assert!(stderr.contains("--token-env"), "{stderr}");
}
