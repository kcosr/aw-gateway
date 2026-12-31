//! Real CLI dispatch with a recording container-runtime fixture; no container
//! engine is needed to verify credential handoff and stdout/stderr separation.
use std::os::fd::FromRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[path = "../src/test_support.rs"]
mod test_support;

const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";

struct Fixture {
    dir: TempDir,
    config: PathBuf,
    called: PathBuf,
    token: PathBuf,
    runtime_called: PathBuf,
}

impl Fixture {
    fn new(helper_body: &str, existing: Option<&str>, state: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gateway.toml");
        let called = dir.path().join("helper-called");
        let runtime_called = dir.path().join("runtime-called");
        let runtime = dir.path().join("runtime");
        let helper = dir.path().join("helper");
        let token = dir.path().join("config/aw-gateway/identity-token");
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            token.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        if let Some(value) = existing {
            std::fs::write(&token, value).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        test_support::write_executable_fixture(
            &helper,
            format!(
                "#!/bin/sh\nprintf called > '{}'\n{helper_body}\n",
                called.display()
            ),
        );
        let user = aw_gateway::paths::UserContext::current().unwrap();
        let inspect = serde_json::json!([{
            "Id": "id", "Name": "ubuntu-dev", "State": {"Running": state == "running", "Pid": 123},
            "Config": {"Labels": {
                "io.aw-gateway.gateway": "true", "io.aw-gateway.user": user.user,
                "io.aw-gateway.uid": user.uid.to_string(), "io.aw-gateway.target": "default",
                "io.aw-gateway.container_id": "ubuntu-dev", "io.aw-gateway.access": "ssh", "io.aw-gateway.mode": "fixed"
            }}
        }]);
        test_support::write_executable_fixture(
            &runtime,
            format!(
                r#"#!/bin/sh
case "$1" in
 container)
  [ "$2" = inspect ] || exit 2
  if test '{state}' = missing; then
    echo '[]'
    echo "Error response from daemon: No such container: $3" >&2
    exit 1
  fi
  printf '%s\n' '{inspect}'
  ;;
 run)
  printf '%s\n' "$@" > '{runtime_called}'
  printf 'AW_IDENTITY_TOKEN=%s\n' "$AW_IDENTITY_TOKEN" > '{runtime_env}'
  echo 'fixture creation stop' >&2
  exit 73
  ;;
 start)
  echo start > '{runtime_called}'
  echo 'fixture restart stop' >&2
  exit 74
  ;;
 port) echo 'fixture endpoint stop' >&2; exit 75 ;;
 *) exit 0 ;;
esac
"#,
                runtime_called = runtime_called.display(),
                runtime_env = dir.path().join("runtime-env").display()
            ),
        );
        std::fs::write(
            &config,
            format!(
                r#"
schema_version = "1"
[runtime]
type = "docker"
program = "{runtime}"
[logging]
console = false
[identity_token]
helper = ["{helper}"]
[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
stop_when_idle = false
[targets.default.workspace]
path = "{workspace}"
state_dir = ".aw-gateway"
[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
readiness = "ssh_only"
[targets.default.container_agent]
enabled = true
control_socket = false
[[targets.default.container_agent.services]]
name = "identity-consumer"
command = ["/bin/true"]
[targets.default.container_agent.services.env]
AW_IDENTITY_TOKEN = {{ inherit = "AW_IDENTITY_TOKEN" }}
"#,
                runtime = runtime.display(),
                helper = helper.display(),
                workspace = dir.path().join("workspace").display()
            ),
        )
        .unwrap();
        Self {
            dir,
            config,
            called,
            token,
            runtime_called,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        command
            .args(["--config", self.config.to_str().unwrap()])
            .env_remove("AW_IDENTITY_TOKEN")
            .env_remove("SSH_ORIGINAL_COMMAND")
            .env("AW_GATEWAY_CONFIG_HOME", self.dir.path().join("config"))
            .env("AW_GATEWAY_STATE_HOME", self.dir.path().join("state"));
        command
    }

    fn update_config(&self, update: impl FnOnce(&mut toml::Value)) {
        let mut config =
            toml::from_str::<toml::Value>(&std::fs::read_to_string(&self.config).unwrap()).unwrap();
        update(&mut config);
        std::fs::write(&self.config, toml::to_string(&config).unwrap()).unwrap();
    }
}

#[test]
fn environment_precedes_helper_and_file_even_when_empty_or_invalid() {
    for value in [TOKEN, "", "invalid"] {
        let fixture = Fixture::new("exit 7", Some("invalid existing file"), "missing");
        // Environment precedence bypasses even unsafe file permissions.
        std::fs::set_permissions(&fixture.token, std::fs::Permissions::from_mode(0o644)).unwrap();
        let output = fixture
            .command()
            .env("AW_IDENTITY_TOKEN", value)
            .args(["up", "default", "--json"])
            .output()
            .unwrap();
        assert!(!fixture.called.exists());
        assert_eq!(
            fixture.runtime_called.exists(),
            value == TOKEN,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
        assert!(output.stdout.is_empty());
        assert_eq!(
            std::fs::read_to_string(&fixture.token).unwrap(),
            "invalid existing file"
        );
    }
}

#[test]
fn initial_up_and_forcecommand_connect_fetch_identity_before_creation() {
    for ssh in [false, true] {
        let fixture = Fixture::new(&format!("printf '%s\\n' {TOKEN}"), None, "missing");
        let mut command = fixture.command();
        if ssh {
            command.env("SSH_ORIGINAL_COMMAND", "connect default");
        } else {
            command.args(["up", "default", "--json"]);
        }
        let output = command.output().unwrap();
        assert!(
            fixture.called.exists(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fixture.runtime_called.exists(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string(&fixture.token).unwrap(), TOKEN);
        let args = std::fs::read_to_string(&fixture.runtime_called).unwrap();
        let environment = std::fs::read_to_string(fixture.dir.path().join("runtime-env")).unwrap();
        assert!(args.contains("AW_IDENTITY_TOKEN"));
        assert!(!args.contains(TOKEN));
        assert!(environment.contains(&format!("AW_IDENTITY_TOKEN={TOKEN}")));
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
    }
}

#[test]
fn helper_failure_warning_reaches_ssh_and_json_stderr_with_safe_fallback() {
    for ssh in [false, true] {
        for existing in [None, Some(TOKEN)] {
            let fixture = Fixture::new(
                "printf 'temporarily\\tunavailable\\007\\r\\n' >&2; exit 9",
                existing,
                "missing",
            );
            let mut command = fixture.command();
            if ssh {
                command.env("SSH_ORIGINAL_COMMAND", "connect default");
            } else {
                command.args(["up", "default", "--json"]);
            }
            let output = command.output().unwrap();
            assert!(
                fixture.called.exists(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(fixture.runtime_called.exists(), existing.is_some());
            assert_eq!(fixture.token.exists(), existing.is_some());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("warning: identity token helper failed"),
                "{stderr}"
            );
            assert!(stderr.contains("temporarily unavailable"), "{stderr}");
            assert!(!stderr.contains('\x07'));
            assert_eq!(
                stderr.contains("no existing credential is available"),
                existing.is_none(),
                "{stderr}"
            );
            assert!(!stderr.contains(TOKEN));
            assert!(output.stdout.is_empty());
        }
    }
}

#[test]
fn status_reuse_and_restart_never_invoke_helper() {
    for (state, action) in [
        ("missing", "status"),
        ("running", "status"),
        ("running", "up"),
        ("stopped", "up"),
    ] {
        let fixture = Fixture::new("exit 7", Some("invalid credential must not be read"), state);
        let output = fixture
            .command()
            .args([action, "default", "--json"])
            .output()
            .unwrap();
        assert!(!fixture.called.exists(), "{state} {action}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("identity token"), "{stderr}");
        if state == "stopped" {
            assert_eq!(
                std::fs::read_to_string(fixture.runtime_called).unwrap(),
                "start\n"
            );
        } else {
            assert!(!fixture.runtime_called.exists());
        }
        if action == "status" {
            assert!(serde_json::from_slice::<serde_json::Value>(&output.stdout).is_ok());
        }
    }
}

#[test]
fn container_without_identity_consumer_never_invokes_helper() {
    let fixture = Fixture::new("exit 7", None, "missing");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let config = config.replace(
        "AW_IDENTITY_TOKEN = { inherit = \"AW_IDENTITY_TOKEN\" }",
        "ORDINARY = { value = \"normal\" }",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let output = fixture
        .command()
        .args(["up", "default", "--json"])
        .output()
        .unwrap();
    assert!(!fixture.called.exists());
    assert!(!fixture.token.exists());
    assert!(
        fixture.runtime_called.exists(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn closed_pipe_writer() -> Stdio {
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    drop(reader);
    writer.into()
}

#[test]
fn helper_failure_falls_back_even_when_stderr_pipe_is_closed() {
    let fixture = Fixture::new(
        "echo 'temporarily unavailable' >&2; exit 9",
        Some(TOKEN),
        "missing",
    );
    let output = fixture
        .command()
        .args(["up", "default", "--json"])
        .stdin(Stdio::null())
        .stderr(closed_pipe_writer())
        .output()
        .unwrap();
    assert!(fixture.called.exists());
    assert!(
        fixture.runtime_called.exists(),
        "Gateway exited before fallback: {}",
        output.status
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "fixture runtime must fail without a panic"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&fixture.token).unwrap(), TOKEN);
    assert!(
        std::fs::read_to_string(fixture.dir.path().join("runtime-env"))
            .unwrap()
            .contains(&format!("AW_IDENTITY_TOKEN={TOKEN}"))
    );
}

#[test]
fn symlinked_credential_ancestor_allows_static_and_helper_credentials() {
    for helper in [false, true] {
        let fixture = Fixture::new(&format!("printf '%s\\n' {TOKEN}"), Some(TOKEN), "missing");
        if !helper {
            fixture.update_config(|config| {
                config.as_table_mut().unwrap().remove("identity_token");
            });
        }
        let linked = fixture.dir.path().join("linked-config");
        symlink(fixture.dir.path().join("config"), &linked).unwrap();
        let output = fixture
            .command()
            .env("AW_GATEWAY_CONFIG_HOME", linked)
            .args(["up", "default", "--json"])
            .output()
            .unwrap();
        assert_eq!(fixture.called.exists(), helper);
        assert!(
            fixture.runtime_called.exists(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string(&fixture.token).unwrap(), TOKEN);
    }
}

#[test]
fn credential_directory_and_file_symlinks_fail_before_helper() {
    for component in ["directory", "file"] {
        let fixture = Fixture::new(&format!("printf '%s\\n' {TOKEN}"), Some(TOKEN), "missing");
        let original = match component {
            "directory" => fixture.token.parent().unwrap().to_path_buf(),
            "file" => fixture.token.clone(),
            _ => unreachable!(),
        };
        let destination = fixture.dir.path().join("symlink-destination");
        std::fs::rename(&original, &destination).unwrap();
        symlink(&destination, &original).unwrap();
        let output = fixture
            .command()
            .args(["up", "default", "--json"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{component}");
        assert!(
            stderr.contains(&format!("open identity token {component}")),
            "{component}: {stderr}"
        );
        assert!(stderr.contains(&original.display().to_string()), "{stderr}");
        assert!(!fixture.called.exists(), "{component}: {stderr}");
        assert!(!fixture.runtime_called.exists(), "{component}: {stderr}");
        assert_eq!(std::fs::read_to_string(&fixture.token).unwrap(), TOKEN);
    }
}

#[test]
fn foreground_signal_stops_a_running_helper_and_cancels_creation() {
    let fixture = Fixture::new(
        r#"echo $$ > "$AW_GATEWAY_CONFIG_HOME/helper.pid.tmp"
mv "$AW_GATEWAY_CONFIG_HOME/helper.pid.tmp" "$AW_GATEWAY_CONFIG_HOME/helper.pid"
exec sleep 60"#,
        Some(TOKEN),
        "missing",
    );
    let pid_file = fixture.dir.path().join("config/helper.pid");
    let mut gateway = fixture
        .command()
        .args(["run", "default", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(
            gateway.try_wait().unwrap().is_none(),
            "Gateway exited before the helper started"
        );
        assert!(Instant::now() < deadline, "helper did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let helper: libc::pid_t = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(gateway.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let output = gateway.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(128 + libc::SIGTERM), "{stderr}");
    assert_eq!(unsafe { libc::kill(helper, 0) }, -1, "helper still running");
    assert!(!fixture.runtime_called.exists());
    assert!(!stderr.contains("identity token helper failed"), "{stderr}");
    assert!(output.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&fixture.token).unwrap(), TOKEN);
}
