//! Real CLI and private helper protocol, with a file-backed, offline provider.
#[path = "modal/admission.rs"]
mod admission;
#[path = "modal/bundle.rs"]
mod bundle;
#[path = "modal/lifecycle.rs"]
mod lifecycle;
#[path = "modal/networking.rs"]
mod networking;
#[path = "modal/peer.rs"]
mod peer;
#[path = "modal/resource_recovery.rs"]
mod resource_recovery;
#[path = "modal/streams.rs"]
mod streams;
#[path = "modal/target_vars.rs"]
mod target_vars;
#[path = "../src/test_support.rs"]
mod test_support;
#[path = "modal/versions.rs"]
mod versions;

use assert_cmd::assert::Assert;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// A free port below the ephemeral range, so that no outgoing connection can
/// take it while the server restarts.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..12_000)
        .map(|_| {
            let offset = std::process::id().wrapping_mul(37) + NEXT.fetch_add(1, Ordering::Relaxed);
            20_000 + (offset % 12_000) as u16
        })
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("no free port")
}

const UP: &[&str] = &["up", "builder", "--session-id", "job"];
const STATUS: &[&str] = &["status", "builder", "--session-id", "job"];
const STOP: &[&str] = &["stop", "builder", "--session-id", "job"];
const REMOVE: &[&str] = &["remove", "builder", "--session-id", "job"];
const RUN: &[&str] = &["run", "builder", "--session-id", "job", "--", "echo"];
const SELECTED: &[&str] = &[
    "up",
    "--var",
    "cpu=8",
    "builder",
    "--session-id",
    "job",
    "--var=ram.size=1024",
];
const WAIT: Duration = Duration::from_secs(12);

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let helper = root.join("helper");
        test_support::write_executable_fixture(&helper, include_bytes!("modal/helper.py"));
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let profile = root.join("profile.toml");
        fs::write(
            &profile,
            "[builder]\ntoken_id = \"sample\"\ntoken_secret = \"credential-canary\"\n",
        )
        .unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            root.join("gateway.toml"),
            format!(
                r#"
schema_version = "1"
logging.console = false
logging.directory = {:?}
context_vars.tenant.required = false
context_vars.project.required = false
[modal]
helper = {helper:?}
config_file = {profile:?}
profile = "builder"
environment = "development"
app = "builds"
app_id = "ap-Example"
[targets.builder]
kind = "modal"
mode = "ephemeral"
image = "im-Example"
max_lifetime = "2h"
[targets.builder.resources]
cpu = 0.25
memory_mib = 512
[targets.builder.modal]
workdir = "/work/src"
idle_timeout = "10m"
exec_timeout = "1m"
max_sandboxes = 2
[launches.compile]
target = "builder"
command = ["build", "--profile", "{{var.profile}}", "{{args}}"]
allow_args = true
env = {{ BUILD_PROFILE = "{{var.profile}}" }}
cwd = "/work/out"
vars.profile = {{ type = "enum", values = ["debug", "release"], default = "debug" }}
"#,
                root.join("logs"),
            ),
        )
        .unwrap();
        Self { dir }
    }

    /// An independent required input and a shared request/limit input.
    fn menu() -> Self {
        let f = Self::new();
        f.change(
            "cpu = 0.25\nmemory_mib = 512",
            r#"cpu = "{var.cpu}"
cpu_limit = "{var.cpu}"
memory_mib = "{var.ram.size}"
memory_limit_mib = 2048
[targets.builder.vars]
cpu = { type = "enum", values = ["0.125", "2", "8"], default = "2", description = "CPU cores" }
"ram.size" = { type = "enum", values = ["512", "1024"], required = true }"#,
        );
        f
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn change(&self, from: &str, to: &str) {
        let file = self.path("gateway.toml");
        let config = fs::read_to_string(&file).unwrap();
        assert!(config.contains(from));
        fs::write(file, config.replace(from, to)).unwrap();
    }

    fn fault(&self, value: &str) {
        fs::write(self.path("fault"), value).unwrap();
    }

    fn events(&self, name: &str) -> Vec<Value> {
        let path = self.path("events");
        if !path.exists() {
            return vec![];
        }
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == name)
            .collect()
    }

    fn expire(&self) {
        let create = self.events("issued-create");
        let generation = create.last().unwrap()["generation"].as_str().unwrap();
        fs::write(
            self.path(&format!("sb-{generation}/terminal")),
            "idle_timeout",
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(assert_cmd::cargo::cargo_bin!("aw-gateway"), args)
    }

    fn command_at(&self, executable: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(executable);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("AW_GATEWAY_CONFIG", self.path("gateway.toml"))
            .env("AW_GATEWAY_STATE_HOME", self.path("state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.path("cfg"))
            .env("AW_GATEWAY_TEST_HOME", self.path("home"))
            .env("MODAL_TOKEN_SECRET", "host-canary")
            .env("HTTPS_PROXY", "host-canary")
            .env("PYTHONPATH", "host-canary")
            .env("PRIVATE_JOB_KEY", "host-canary")
            .args(args);
        cmd
    }

    #[track_caller]
    fn check_helper(&self) {
        if let Ok(trace) = fs::read_to_string(self.path("fixture-error")) {
            panic!("unexpected helper failure\n{trace}");
        }
    }

    #[track_caller]
    fn check(&self, command: Command, input: Vec<u8>) -> Assert {
        let result = assert_cmd::Command::from_std(command)
            .timeout(WAIT)
            .write_stdin(input)
            .assert();
        self.check_helper();
        let output = result.get_output();
        assert!(
            output.status.code().is_some(),
            "gateway timed out or died: {result}"
        );
        assert_private(&output.stdout);
        assert_private(&output.stderr);
        result
    }

    #[track_caller]
    fn invoke(&self, args: &[&str]) -> Assert {
        self.check(self.command(args), vec![])
    }

    #[track_caller]
    fn with_json(&self, args: &[&str]) -> Assert {
        let mut cmd = self.command(args);
        cmd.arg("--json");
        self.check(cmd, vec![])
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        parse(self.with_json(args).success())
    }

    #[track_caller]
    fn failed_json(&self, args: &[&str]) -> Value {
        parse(self.with_json(args).failure())
    }

    fn state(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut entries = BTreeMap::new();
        snapshot(&self.path("state/aw-gateway/modal"), &mut entries);
        entries
    }

    fn only_active_record(&self) -> PathBuf {
        let mut records = self
            .state()
            .into_keys()
            .filter(|path| path.parent().unwrap().ends_with("active"));
        let path = records.next().expect("missing active record");
        assert!(records.next().is_none(), "unexpected extra record");
        path
    }

    fn pause(&self, point: &str, args: &[&str]) -> Pending {
        self.fault(point);
        let mut child = Pending(
            self.command(args)
                .stdin(Stdio::null())
                .stdout(if args.contains(&"--json") {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + WAIT;
        while !self.path(point).exists() {
            self.check_helper();
            assert_eq!(child.0.try_wait().unwrap(), None, "exited before {point}");
            assert!(Instant::now() < deadline, "did not reach {point}");
            std::thread::sleep(Duration::from_millis(10));
        }
        self.fault("");
        child
    }
}

#[track_caller]
fn parse(result: Assert) -> Value {
    serde_json::from_slice(&result.get_output().stdout).unwrap_or_else(|_| panic!("{result}"))
}

fn assert_private(bytes: &[u8]) {
    for marker in ["host-canary", "helper-canary", "credential-canary"] {
        assert!(
            !bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
            "exposed {marker}"
        );
    }
}

fn snapshot(dir: &Path, entries: &mut BTreeMap<PathBuf, Vec<u8>>) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            snapshot(&path, entries);
        } else {
            entries.insert(path.clone(), fs::read(path).unwrap());
        }
    }
}

/// A test-owned foreground CLI. Always reap it, including after a failed assertion.
struct Pending(Child);

impl Pending {
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "gateway did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
