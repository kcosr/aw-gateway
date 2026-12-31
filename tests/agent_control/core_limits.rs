use super::*;
use predicates::str::contains;
use std::fs;

const AGENT: &str = env!("CARGO_BIN_EXE_aw-container-agent");
const BOOTSTRAP: &str = env!("CARGO_BIN_EXE_aw-container-bootstrap");
const FLAG: &str = "--preserve-core-for";

pub(super) fn read_limits(output: &str) -> Vec<(&str, &str)> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("Max core file size"))
        .map(|limits| {
            let mut fields = limits.split_whitespace();
            (fields.next().unwrap(), fields.next().unwrap())
        })
        .collect()
}

#[test]
fn both_entrypoints_reject_invalid_grants_before_loading_config() {
    for binary in [AGENT, BOOTSTRAP] {
        for args in [
            &["--preserve-core-for=worker"][..],
            &["--log-level", "warn", FLAG, "worker"],
            &[FLAG, "worker", FLAG, "other"],
            &[FLAG, ""],
            &[FLAG, ".worker"],
            &[FLAG, "worker,,other"],
            &[FLAG, "worker,worker"],
        ] {
            assert_cmd::Command::new(binary)
                .env_clear()
                .args(args)
                .args(["--config", "/dev/null"])
                .assert()
                .failure()
                .stderr(contains(FLAG));
        }
    }
    for args in [["config", "validate"], ["service", "list"]] {
        assert_cmd::Command::new(AGENT)
            .env_clear()
            .args([FLAG, "worker", "--config", "/dev/null"])
            .args(args)
            .assert()
            .failure()
            .stderr(contains(FLAG));
    }
}

#[test]
fn agent_checks_service_names_and_identity_before_consuming_the_token() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("agent.toml");
    fs::write(
        &config,
        r#"
schema_version = "1"
[container_agent]
control_socket = false
[[container_agent.services]]
name = "worker"
command = ["true"]
[container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
"#,
    )
    .unwrap();

    // No token is present. Selection errors must take precedence over missing identity.
    for (name, error) in [
        ("absent", "unknown service"),
        ("worker", "deployment identity"),
    ] {
        assert_cmd::Command::new(AGENT)
            .env_clear()
            .args([FLAG, name, "--config"])
            .arg(&config)
            .assert()
            .failure()
            .stderr(contains(error));
    }
}

#[test]
fn direct_and_bootstrapped_agents_preserve_only_selected_service_limits() {
    let limits = fs::read_to_string("/proc/self/limits").unwrap();
    let inherited = read_limits(&limits)[0].1;
    let kib = match inherited {
        "unlimited" => 1024,
        bytes => (bytes.parse::<u64>().unwrap() / 1024).min(1024),
    };
    for binary in [AGENT, BOOTSTRAP] {
        check_limits(binary, "0", true);
        if inherited == "unlimited" {
            check_limits(binary, "unlimited", true);
        }
        check_limits(binary, &kib.to_string(), false);
        if kib > 0 {
            check_limits(binary, &kib.to_string(), true);
        }
    }
}

fn check_limits(binary: &str, kib: &str, preserve: bool) {
    let dir = tempdir().unwrap();
    let root = dir.path().display();
    let config = dir.path().join("agent.toml");
    let bootstrap = dir.path().join("bootstrap.toml");
    let state = dir.path().join("state");
    // Exercise the user-switch hooks on runners that can change accounts.
    let user = if unsafe { libc::geteuid() } == 0 {
        "nobody"
    } else {
        "root"
    };
    let probe = "grep '^Max core file size' /proc/self/limits";
    fs::write(
        &config,
        format!(
            r#"
schema_version = "1"
[container_agent]
control_socket = false
service_catalog = "{root}/public/catalog.json"
[[container_agent.services]]
name = "container-sshd"
cwd = "{root}"
command = ["/bin/bash", "-ec", "{probe}; ulimit -Sc hard; {probe}; if [ ! -e retry ]; then touch retry; exit 1; fi; echo done"]
restart = "on_failure"
restart_backoff = "10ms"
[[container_agent.services]]
name = "worker"
user = "{user}"
command = ["/bin/sh", "-ec", "{probe}; echo done"]
restart = "never"
[[container_agent.services]]
name = "sibling"
command = ["/bin/sh", "-ec", "{probe}; echo done"]
restart = "never"
"#
        ),
    )
    .unwrap();

    // Set both limits only in the subprocess. A nonzero soft limit must be cleared.
    let mut command = Command::new("/bin/bash");
    command.env_clear().args([
        "-ec",
        r#"ulimit -c "$1"; shift; exec "$@""#,
        "setup",
        kib,
        binary,
    ]);
    if preserve {
        command.args([FLAG, "container-sshd,worker"]);
    }
    command.arg("--config").arg(&config);
    if binary == BOOTSTRAP {
        fs::write(
            &bootstrap,
            format!(
                r#"
schema_version = "2"
agent_program = "{AGENT}"
agent_config = "{root}/agent.toml"
skip_identity_prepare = true
chown_existing_identity_dirs = false
[identity]
session_user = "awuser"
session_uid = 2450
session_gid = 2450
session_home = "{root}"
session_shell = "/bin/sh"
state_dir = "{root}/state"
[[steps]]
name = "root-step"
command = ["/bin/sh", "-ec", "grep '^Max core file size' /proc/$PPID/limits; {probe}"]
[[steps]]
name = "user-step"
user = "{user}"
command = ["/bin/sh", "-ec", "{probe}"]
"#
            ),
        )
        .unwrap();
        command.arg("--bootstrap-config").arg(bootstrap);
    }

    let stderr = dir.path().join("stderr");
    let stdout = dir.path().join("stdout");
    let mut child = KillOnDrop(
        command
            .env("AW_CONTAINER_STATE_DIR", &state)
            .env("AW_CONTAINER_AGENT_LOG_LEVEL", "warn")
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );

    let hard = match (preserve, kib) {
        (false, _) => "0".to_owned(),
        (true, "unlimited") => "unlimited".to_owned(),
        (true, n) => (n.parse::<u64>().unwrap() * 1024).to_string(),
    };
    let locked = ("0", "0");
    let selected = ("0", hard.as_str());
    let raised = (hard.as_str(), hard.as_str());
    for (name, expected) in [
        ("container-sshd", &[selected, raised, selected, raised][..]),
        ("worker", &[selected]),
        ("sibling", &[locked]),
    ] {
        let log = state.join(format!("logs/{name}.log"));
        wait_for_file_contains(&log, "done");
        let output = fs::read_to_string(log).unwrap();
        assert_eq!(read_limits(&output), expected, "{binary} {name}: {output}");
    }
    let limits = fs::read_to_string(format!("/proc/{}/limits", child.id())).unwrap();
    assert_eq!(read_limits(&limits), [selected]);
    if binary == BOOTSTRAP {
        let output = fs::read_to_string(stdout).unwrap();
        assert_eq!(read_limits(&output), [selected, locked, locked]);
    }
    signal_process(&child, libc::SIGTERM);
    assert!(wait_for_child_exit(&mut child).success());
    let logs = fs::read_to_string(stderr).unwrap();
    assert_eq!(
        logs.matches("inherited hard RLIMIT_CORE is zero").count(),
        usize::from(preserve && kib == "0"),
        "{logs}"
    );
}
