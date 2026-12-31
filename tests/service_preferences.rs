use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn service_commands_bypass_private_agent_configuration_and_logging() {
    let temp = tempfile::tempdir().unwrap();
    let private_config = temp.path().join("private.toml");
    let catalog = temp.path().join("catalog.json");
    std::fs::write(&private_config, "not valid TOML {{{").unwrap();
    std::fs::write(&catalog, r#"{"services":[]}"#).unwrap();
    Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"))
        .env("AW_CONTAINER_AGENT_CONFIG", &private_config)
        .args(["service", "list", "--catalog"])
        .arg(&catalog)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Saved preferences (not process status)",
        ));
}

#[test]
fn missing_catalog_and_unknown_services_have_actionable_errors() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = temp.path().join("catalog.json");
    Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"))
        .args(["service", "--catalog"])
        .arg(&catalog)
        .args(["enable", "worker"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("agent must publish it first"));
    std::fs::write(&catalog, r#"{"services":[]}"#).unwrap();
    Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"))
        .args(["service", "--catalog"])
        .arg(&catalog)
        .args(["enable", "worker"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not available for this user"));
}

#[test]
fn agent_publishes_catalog_at_configured_path_for_standalone_cli() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    struct AgentProcess(std::process::Child);
    impl Drop for AgentProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let catalog = temp.path().join("public/services.json");
    let config = temp.path().join("private.toml");
    let username_output = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    assert!(username_output.status.success());
    let username = String::from_utf8(username_output.stdout).unwrap();
    let username = username.trim();
    let service_name = format!("aw-preference-test-{}", std::process::id());
    let config_content = format!(
        r#"
schema_version = "1"
[container_agent]
control_socket = false
service_catalog = {catalog:?}
[[container_agent.services]]
name = {service_name:?}
user = {username:?}
command = ["/bin/false"]
required = false
restart = "never"
[container_agent.services.enablement]
kind = "user_marker"
"#,
        catalog = catalog.display().to_string(),
    );
    std::fs::write(&config, config_content).unwrap();
    let log_path = temp.path().join("agent.stderr");
    let mut command =
        std::process::Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"));
    command
        .arg("--config")
        .arg(&config)
        .env("AW_CONTAINER_STATE_DIR", temp.path().join("state"))
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log_path).unwrap());
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    let mut agent = AgentProcess(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !catalog.exists() {
        assert!(
            agent.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "agent failed to publish catalog: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        catalog
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        catalog.metadata().unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(value["services"][0]["name"], service_name);
    assert_eq!(value["services"][0]["user"], username);
    assert!(value["services"][0].get("command").is_none());
    Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"))
        .env(
            "AW_CONTAINER_AGENT_CONFIG",
            temp.path().join("missing-private.toml"),
        )
        .env("HOME", temp.path().join("unused-home"))
        .args(["service", "--catalog"])
        .arg(&catalog)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "{service_name}\tdisabled"
        )));
}
