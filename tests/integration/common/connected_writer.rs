//! Submit fixture writes through the client that binds them to a Git checkout.
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

pub(crate) fn request(
    root: &Path,
    hub: &str,
    token_file: &Path,
    command: &str,
    body: &Value,
) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .current_dir(root)
        .env_clear()
        .env("HOME", token_file.parent().unwrap())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("AGENTSCM_HUB_URL", hub)
        .env("AGENTSCM_HUB_TOKEN_FILE", token_file)
        .args(["--no-telemetry", "work", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), body).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "work {command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
