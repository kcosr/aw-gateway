//! Exercise targeted CLI operations against one stateful Podman fixture.
use assert_cmd::Command;
use aw_gateway::paths::UserContext;
use serde_json::{Value, json};
use std::fs;
use tempfile::TempDir;

use crate::helpers::write_executable;

fn running_container() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let user = UserContext::current().unwrap();
    for (file, running, pid) in [("container", true, 123), ("stopped", false, 0)] {
        let inspect = json!([{
            "Id": "abc123", "Name": "worker-abc123",
            "State": {"Running": running, "Pid": pid},
            "Config": {"Labels": {
                "io.aw-gateway.gateway": "true", "io.aw-gateway.user": user.user,
                "io.aw-gateway.uid": user.uid.to_string(), "io.aw-gateway.target": "worker",
                "io.aw-gateway.container_id": "worker-abc123", "io.aw-gateway.session_id": "abc123",
                "io.aw-gateway.access": "runtime_exec"
            }}
        }]);
        fs::write(root.join(file), inspect.to_string()).unwrap();
    }
    write_executable(
        &root.join("podman"),
        r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$*" in
  "container inspect --log-level=error worker-abc123"|"container inspect --log-level=error abc123"|"container exists --log-level=error worker-abc123"|"container exists --log-level=error abc123")
    if test -f fault; then
      echo 'Error: unable to connect to local service: no such file or directory' >&2
      exit 125
    fi
    if test "$2" = exists; then
      test -f container || exit 1
      exit 0
    fi
    if ! test -f container; then
      echo '[]'
      echo "Error: no such container $4" >&2
      exit 125
    fi
    cat container ;;
  "run "*"--name worker-abc123 "*)
    python3 - "$@" <<'PY'
import json, sys
from pathlib import Path
state = json.loads(Path("initial").read_text())
state[0]["Config"]["Labels"] = dict(
    sys.argv[i+1].split("=", 1) for i, arg in enumerate(sys.argv) if arg == "--label"
)
Path("container").write_text(json.dumps(state))
PY
    ;;
  "exec "*aw-gateway-marker-list*) exit 0 ;;
  "stop abc123") mv stopped container ;;
  "rm abc123") rm container ;;
  "unshare rm -rf -- $PWD/aw-gateway/work-abc123") touch workspace-cleanup ;;
  *) echo "unexpected command: $*" >&2; exit 2 ;;
esac
"#,
    );
    fs::write(
        root.join("gateway.toml"),
        format!(
            r#"
schema_version = "1"
default_target = "worker"
[runtime]
type = "podman"
program = "{root}/podman"
[logging]
console = false
[targets.worker]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true
access.method = "runtime_exec"
container_agent.enabled = false
workspace.path = "{root}/aw-gateway/work-{{session_id}}"
workspace.state_dir = ".aw-gateway"
workspace.cleanup = "always"
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
"#,
            root = root.display(),
        ),
    )
    .unwrap();
    dir
}

fn command(dir: &TempDir, action: &str) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
    cmd.arg("--config")
        .arg(dir.path().join("gateway.toml"))
        .args([action, "worker", "--session-id", "abc123"])
        .env_remove("SSH_ORIGINAL_COMMAND")
        .env("AW_GATEWAY_STATE_HOME", dir.path().join("state"))
        .env("AW_GATEWAY_CONFIG_HOME", dir.path().join("config"));
    if action == "status" {
        cmd.arg("--json");
    }
    cmd
}

fn status(dir: &TempDir) -> Value {
    let result = command(dir, "status").assert().success();
    serde_json::from_slice(&result.get_output().stdout).unwrap()
}

#[test]
fn creation_requires_a_confirmed_miss() {
    let dir = running_container();
    let root = dir.path();
    fs::rename(root.join("container"), root.join("initial")).unwrap();
    fs::write(root.join("fault"), "").unwrap();
    command(&dir, "up")
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "unable to connect to local service",
        ));
    assert!(!root.join("container").exists());
    fs::remove_file(root.join("fault")).unwrap();
    command(&dir, "up").assert().success();
    assert_eq!(status(&dir)["container_pid"], 123);
}

#[test]
fn inspection_failure_is_not_absence_and_removal_can_be_retried() {
    let dir = running_container();
    fs::create_dir_all(dir.path().join("aw-gateway/work-abc123")).unwrap();
    let cleanup = dir.path().join("workspace-cleanup");
    let live = status(&dir);
    assert_eq!(live["container"], "worker-abc123");
    assert_eq!(live["status"], "container-running");
    assert_eq!(live["container_pid"], 123);

    let fault = dir.path().join("fault");
    fs::write(&fault, "").unwrap();
    for action in ["remove", "status"] {
        command(&dir, action)
            .assert()
            .failure()
            .stdout("")
            .stderr(predicates::str::contains(
                "unable to connect to local service",
            ));
    }
    assert!(!cleanup.exists());
    fs::remove_file(fault).unwrap();

    assert_eq!(status(&dir)["container_pid"], live["container_pid"]);
    command(&dir, "remove")
        .assert()
        .success()
        .stdout("removed worker-abc123\n");
    assert!(!dir.path().join("container").exists());
    assert!(cleanup.exists());
    assert_eq!(status(&dir).get("container"), Some(&Value::Null));
    command(&dir, "remove")
        .assert()
        .success()
        .stdout("not found\n");
}

#[test]
fn stopped_container_is_still_present_until_removed() {
    let dir = running_container();
    command(&dir, "stop").assert().success();
    let stopped = status(&dir);
    assert_eq!(stopped["status"], "not-running");
    assert_eq!(stopped["container"], "worker-abc123");
    command(&dir, "remove")
        .assert()
        .success()
        .stdout("removed worker-abc123\n");
    assert!(!dir.path().join("container").exists());
}

#[cfg(feature = "peer")]
#[test]
fn listener_configuration_cannot_disable_local_operations() {
    for invalid in [
        "[http]\nenabled = true\nenabled_actions = ['up']",
        "[http]\nlisten = 'not an address'",
    ] {
        let dir = running_container();
        let path = dir.path().join("gateway.toml");
        let gateway = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            format!("{gateway}\n[ssh_dispatch]\nenabled_actions = ['help', 'status']\n{invalid}\n"),
        )
        .unwrap();
        let run = || {
            let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
            cmd.arg("--config")
                .arg(&path)
                .env_remove("SSH_ORIGINAL_COMMAND")
                .env("AW_GATEWAY_STATE_HOME", dir.path().join("state"))
                .env("AW_GATEWAY_CONFIG_HOME", dir.path().join("config"));
            cmd
        };
        run()
            .args(["config", "validate"])
            .assert()
            .failure()
            .stderr(predicates::str::contains("invalid HTTP settings"));
        run()
            .arg("http")
            .assert()
            .failure()
            .stderr(predicates::str::contains("invalid HTTP settings"));
        run()
            .env("SSH_ORIGINAL_COMMAND", "help")
            .assert()
            .success()
            .stdout(predicates::str::contains("AW Gateway commands"));
        command(&dir, "stop").assert().success();
        run().args(["reconcile", "worker"]).assert().success();
    }
}
