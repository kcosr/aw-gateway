#![cfg(target_os = "linux")]

use assert_cmd::Command;
use aw_gateway::{config::GatewayConfig, paths::UserContext};
use predicates::str::contains;
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};
use tempfile::TempDir;

const SAMPLE: &str = include_str!("../examples/podman/gateway-owner.toml");

#[test]
fn docker_owner_requires_an_explicit_local_socket_and_gateway_lifecycle() {
    let docker = include_str!("../examples/docker/gateway-owner.toml");
    let config: GatewayConfig = toml::from_str(docker).unwrap();
    config.validate().unwrap();
    for changed in [
        docker.replace("unix:///var/run/docker.sock", "tcp://engine.example:2376"),
        docker.replace("docker_host = \"unix:///var/run/docker.sock\"", ""),
        docker.replace("--pull=never", "--restart=always"),
        SAMPLE.replace("--pull=never", "--rm"),
    ] {
        let config: GatewayConfig = toml::from_str(&changed).unwrap();
        assert!(config.validate().is_err());
    }
}

#[test]
fn owner_profiles_are_reserved_for_exclusive_local_targets() {
    let config: GatewayConfig = toml::from_str(SAMPLE).unwrap();
    config.validate().unwrap();
    for (from, to) in [
        ("podman", "docker"),
        ("runtime_exec", "ssh"),
        ("stop_when_idle = true", "stop_when_idle = false"),
        ("remove_on_stop = true", "remove_on_stop = false"),
        ("idle_grace = \"0s\"", "idle_grace = \"1s\""),
        ("enabled = true", "enabled = false"),
        (
            "enabled = true",
            "enabled = true, service_catalog = \"/tmp/services.json\"",
        ),
        ("TOKIO_WORKER_THREADS", "AW_GATEWAY_OWNER"),
        ("/bin/cat", "cat"),
        ("required = true", "required = false"),
        ("LANG", "AW_AUTHENTICATED_UID"),
        ("cwd = \"/work\"", "cwd = \"/work/..\""),
        ("LANG", "LANG\", \"LANG"),
    ] {
        let changed: GatewayConfig = toml::from_str(&SAMPLE.replace(from, to)).unwrap();
        assert!(changed.validate().is_err(), "accepted {to}");
    }
    let with_launch: GatewayConfig = toml::from_str(&format!(
        "{SAMPLE}\n[launches.test]\ntarget = \"sandbox\"\ncommand = [\"/bin/true\"]"
    ))
    .unwrap();
    assert!(
        format!("{:#}", with_launch.validate().unwrap_err()).contains("exclusive owner target")
    );
}

#[test]
fn owner_allows_agent_relay_and_context_without_enabling_bearer_for_standard_exec() {
    let relay = r#"
[targets.sandbox.container_agent]
enabled = true
access_flow_execution_context = "internal"
[targets.sandbox.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384
[targets.sandbox.container_agent.access_flow_relay.presentation]
kind = "bearer_environment"
variable = "AW_ACCESS_FLOW_TEST_TOKEN"
[[targets.sandbox.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]
[targets.sandbox.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/acl-proxy/http.sock"
"#;
    let sample = SAMPLE.replace("container_agent = { enabled = true }", "");
    let (base, profiles) = sample
        .split_once("[targets.sandbox.owner_profiles")
        .unwrap();
    let connected = format!("{base}{relay}\n[targets.sandbox.owner_profiles{profiles}");
    let config: GatewayConfig = toml::from_str(&connected).unwrap();
    config.validate().unwrap();
    let ordinary: GatewayConfig = toml::from_str(&format!("{base}{relay}")).unwrap();
    assert!(format!("{:#}", ordinary.validate().unwrap_err()).contains("bearer consumers"));
}

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let sample = SAMPLE
        .replace(
            "type = \"podman\"",
            &format!("type = \"podman\"\nprogram = \"{path}/runtime\""),
        )
        .replace(".cache/aw-gateway", &format!("{path}/aw-gateway"))
        .replace("/run/user/{uid}/aw-owner", &format!("{path}/ctl"));
    fs::write(dir.path().join("gateway.toml"), sample).unwrap();
    let runtime = dir.path().join("runtime");
    fs::write(
        &runtime,
        r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$*" in
  "container inspect --log-level=error sandbox-abc123") cat container ;;
  *) echo "$*" >> unexpected; exit 125 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn command(dir: &TempDir, args: &[&str]) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
    cmd.arg("--config")
        .arg(dir.path().join("gateway.toml"))
        .args(args)
        .env_remove("SSH_ORIGINAL_COMMAND")
        .env("AW_GATEWAY_CONFIG_HOME", dir.path().join("config"))
        .env("AW_GATEWAY_STATE_HOME", dir.path().join("state"));
    cmd
}

#[cfg(feature = "peer")]
#[test]
fn a_worker_target_cannot_be_published_as_a_build_profile() {
    let dir = fixture();
    let path = dir.path().join("gateway.toml");
    let config = fs::read_to_string(&path).unwrap();
    let worker = config
        .split_once("[targets.sandbox.owner_profiles.shell]")
        .unwrap()
        .0;
    fs::write(
        &path,
        format!(
            r#"{worker}
[http]
listen = "127.0.0.1:8080"
max_sessions = 1
max_lifetime = "1h"
idle_timeout = "2m"
command_timeout = "1m"
[http.callers.lab]
token_hashes = ["{}"]
profiles = ["checks"]
max_sessions = 1
[http.profiles.checks]
target = "sandbox"
capabilities = ["run"]
"#,
            "a".repeat(64)
        ),
    )
    .unwrap();
    command(&dir, &["config", "validate"])
        .assert()
        .failure()
        .stderr(contains("owner targets cannot be exported"));
}

#[test]
fn advertised_digest_covers_defaulted_fields_in_canonical_order() {
    let dir = fixture();
    let result = command(&dir, &["targets", "--json"]).assert().success();
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(json[0]["owner_pty_slots"], 4);
    assert_eq!(
        json[0]["owner_profiles_sha256"],
        json!({"echo":"4c03d22eb600fae76db5d38401ee55b16ba33e2d286d332cda8a38cc0b963375","shell":"cfd043d04c1ccb21c8b96dd07f0f27e2801b8eb043ca00686a00ba0be22bf6b3"})
    );
    let path = dir.path().join("gateway.toml");
    let sample = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        sample
            .split_once("[targets.sandbox.owner_profiles.shell]")
            .unwrap()
            .0,
    )
    .unwrap();
    let worker = command(&dir, &["targets", "--json"]).assert().success();
    let worker: serde_json::Value = serde_json::from_slice(&worker.get_output().stdout).unwrap();
    assert_eq!(worker[0]["owner_pty_slots"], 0);
    assert_eq!(
        worker[0]["owner_profiles_sha256"],
        json!({"echo":json[0]["owner_profiles_sha256"]["echo"]})
    );
    assert!(!json.to_string().contains("/bin/bash"));
}

#[test]
fn owner_pty_slots_are_inherited_bounded_and_independent_of_profile_identity() {
    let dir = fixture();
    let file = dir.path().join("gateway.toml");
    let template = SAMPLE.replace(
        "[targets.sandbox]",
        r#"[target_templates.limit]
owner_pty_slots = 6

[targets.sandbox]
use = ["limit"]"#,
    );
    let advertised = |input: &str| {
        fs::write(&file, input).unwrap();
        let result = command(&dir, &["targets", "--json"]).assert().success();
        let value: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        value[0].clone()
    };
    let inherited = advertised(&template);
    assert_eq!(inherited["owner_pty_slots"], 6);
    for limit in [0, 1, 64] {
        let cfg = template.replace("mode =", &format!("owner_pty_slots = {limit}\nmode ="));
        let changed = advertised(&cfg);
        assert_eq!(changed["owner_pty_slots"], limit);
        assert_eq!(
            changed["owner_profiles_sha256"],
            inherited["owner_profiles_sha256"]
        );
    }
    for cfg in [
        template.replace("owner_pty_slots = 6", "owner_pty_slots = 65"),
        template
            .split_once("[targets.sandbox.owner_profiles")
            .unwrap()
            .0
            .to_owned(),
    ] {
        fs::write(&file, cfg).unwrap();
        command(&dir, &["config", "validate"])
            .assert()
            .failure()
            .stderr(contains("owner_pty_slots"));
    }
}

#[test]
fn ordinary_access_is_refused_before_runtime_execution() {
    let dir = fixture();
    for verb in ["shell", "up", "run"] {
        let mut cmd = command(&dir, &[verb, "sandbox", "--session-id", "abc123"]);
        if verb == "run" {
            cmd.args(["--", "/bin/echo"]);
        }
        cmd.assert()
            .failure()
            .stderr(contains("exclusive owner target"));
    }
    command(
        &dir,
        &[
            "cp",
            "--session-id",
            "abc123",
            "sandbox:/work/input",
            "copy",
        ],
    )
    .current_dir(dir.path())
    .assert()
    .failure()
    .stderr(contains("exclusive owner target"));
    assert!(!dir.path().join("unexpected").exists());
}

#[test]
fn owner_refuses_both_stopped_and_running_instances_without_mutation() {
    let host = UserContext::current().unwrap();
    if host.uid == 0 || host.gid == 0 {
        // The command requires a non-root host.
        return;
    }
    let dir = fixture();
    for (running, pid) in [(false, 0), (true, 321)] {
        let container = json!([{
            "Id":"abc123", "Name":"sandbox-abc123",
            "State":{"Running":running, "Pid":pid}, "Config":{"Labels":{}}
        }]);
        fs::write(dir.path().join("container"), container.to_string()).unwrap();
        command(&dir, &["owner", "sandbox", "--session-id", "abc123"])
            .assert()
            .failure()
            .stderr(contains("owner requires a fresh container"));
    }
    assert!(!dir.path().join("unexpected").exists());
    assert!(!dir.path().join("ctl/sandbox-abc123/owner.sock").exists());
}
