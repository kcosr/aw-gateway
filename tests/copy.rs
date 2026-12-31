//! Run the installed-form CLI against offline engines that execute the
//! embedded Python guest. All paths and state live in one private fixture.
#[path = "copy/exclusions.rs"]
mod exclusions;
#[path = "copy/safety.rs"]
mod safety;
#[path = "../src/test_support.rs"]
mod test_support;
#[path = "copy/transfers.rs"]
mod transfers;

use assert_cmd::assert::Assert;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(25);

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new(engine: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["host", "guest", "home"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(root.join("engine"), engine).unwrap();
        let program = root.join("program");
        test_support::write_executable_fixture(&program, include_bytes!("copy/engine.py"));
        let config = if engine == "modal" {
            let profile = root.join("profile.toml");
            fs::write(&profile, "[builder]\n").unwrap();
            fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
            format!(
                r#"
[modal]
helper = {program:?}
config_file = {profile:?}
profile = "builder"
environment = "dev"
app = "copy"
app_id = "ap-Test"
[targets.box]
kind = "modal"
mode = "ephemeral"
image = "im-Test"
max_lifetime = "30m"
[targets.box.resources]
cpu = 0.25
memory_mib = 512
[targets.box.modal]
workdir = "/tmp"
idle_timeout = "10m"
exec_timeout = "1m"
max_sandboxes = 1
"#
            )
        } else {
            fs::write(root.join("name"), "copy-box").unwrap();
            format!(
                r#"
default_target = "box"
[runtime]
type = "{engine}"
program = {program:?}
[targets.box]
image = "test/worker"
access.method = "runtime_exec"
container_agent.enabled = false
mode = "fixed"
name = "copy-box"
stop_when_idle = false
remove_on_stop = false
workspace.path = {:?}
"#,
                root.join("workspace")
            )
        };
        fs::write(root.join("gateway.toml"), format!(
            "schema_version = \"1\"\nlogging.console = false\nlogging.directory = {:?}\n{config}",
            root.join("logs")
        )).unwrap();
        Self { _dir: dir, root }
    }

    fn host(&self, name: &str) -> PathBuf {
        self.root.join("host").join(name)
    }

    fn guest(&self, name: &str) -> PathBuf {
        self.root.join("guest").join(name)
    }

    fn remote(&self, name: &str) -> String {
        format!("box:{}", self.guest(name).display())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        cmd.current_dir(self.host(""))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("AW_GATEWAY_TEST_HOME", self.root.join("home"))
            .env("AW_GATEWAY_CONFIG_HOME", self.root.join("config"))
            .env("AW_GATEWAY_STATE_HOME", self.root.join("state"))
            .env("AW_GATEWAY_CONFIG", self.root.join("gateway.toml"))
            .args(args);
        cmd
    }

    #[track_caller]
    fn check(&self, command: Command) -> Assert {
        let result = assert_cmd::Command::from_std(command)
            .timeout(WAIT)
            .assert();
        self.assert_engine();
        assert!(
            result.get_output().status.code().is_some(),
            "CLI timed out or died: {result}"
        );
        result
    }

    #[track_caller]
    fn cli(&self, args: &[&str]) -> Assert {
        self.check(self.command(args))
    }

    #[track_caller]
    fn assert_engine(&self) {
        if let Ok(trace) = fs::read_to_string(self.root.join("fixture-error")) {
            panic!("unexpected fixture failure\n{trace}");
        }
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        let log = self.root.join("events");
        if !log.exists() {
            return vec![];
        }
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["kind"] == kind)
            .collect()
    }

    fn fault(&self, name: &str) {
        fs::write(self.root.join("fault"), name).unwrap();
    }
}

/// Keep test-owned foreground commands bounded even on codec or engine errors.
struct Foreground(Child);

impl Foreground {
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "copy command did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
