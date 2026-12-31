//! Real Gateway CLI with the single-instance, offline engine from reconcile.
//! The engine derives native limits from argv independently of the label.
#[path = "container_resources/admission.rs"]
mod admission;
#[path = "container_resources/core_limits.rs"]
mod core_limits;
#[path = "container_resources/evidence.rs"]
mod evidence;
#[path = "container_resources/lifecycle.rs"]
mod lifecycle;
#[path = "container_resources/listener.rs"]
mod listener;
#[path = "container_resources/networking.rs"]
mod networking;

use assert_cmd::assert::Assert;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

const RUNTIME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/reconcile-runtime.py"
);
const ENGINES: [&str; 3] = ["podman", "docker", "colima"];
const LABEL: &str = "io.aw-gateway.resources";
const MENU: &str = r#"resources.cpu_limit = "{var.cores}"
resources.memory_limit_mib = 512
vars.cores = { type = "enum", values = ["1.25", "2"], default = "2" }"#;
const UP: &[&str] = &["up", "build", "--var=cores=1.25"];
const RUN: &[&str] = &["run", "build", "--", "work"];
const IDLE: &str = r#"stop_when_idle = true
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
idle_cleanup.idle_grace = "0s""#;

struct Fixture {
    dir: TempDir,
    kind: &'static str,
}

impl Fixture {
    fn new(kind: &'static str, limits: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("guest")).unwrap();
        let endpoint = match kind {
            "podman" => "",
            "docker" => r#"docker_host = "unix:///unused/test.sock""#,
            "colima" => r#"profile = "reconcile""#,
            _ => unreachable!(),
        };
        fs::write(
            root.join("gateway.toml"),
            format!(
                r#"
schema_version = "1"
default_target = "build"
logging.console = false
logging.directory = {:?}
[runtime]
type = "{kind}"
program = "{RUNTIME}"
{endpoint}
[targets.build]
image = "test/worker"
access.method = "runtime_exec"
container_agent.enabled = false
mode = "fixed"
name = "builder"
stop_when_idle = false
remove_on_stop = false
workspace.path = {:?}
workspace.state_dir = ".aw"
{limits}
[launches.compile]
target = "build"
command = ["compile", "{{var.cores}}"]
vars.cores = {{ type = "enum", values = ["1.25", "2"], default = "2" }}
"#,
                root.join("logs"),
                root.join("aw-gateway/work")
            ),
        )
        .unwrap();
        Self { dir, kind }
    }

    fn ephemeral(disposable: bool) -> Self {
        let f = Self::new("docker", MENU);
        f.change(
            "mode = \"fixed\"\nname = \"builder\"\nstop_when_idle = false",
            &format!("mode = \"ephemeral\"\nephemeral_name = \"builder-{{session_id}}\"\n{IDLE}"),
        );
        f.change("aw-gateway/work", "aw-gateway/work-{session_id}");
        if disposable {
            f.change("remove_on_stop = false", "remove_on_stop = true");
        }
        f
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.path().join(file)
    }

    fn change(&self, from: &str, to: &str) {
        let file = self.path("gateway.toml");
        let original = fs::read_to_string(&file).unwrap();
        assert!(original.contains(from));
        fs::write(file, original.replacen(from, to, 1)).unwrap();
    }

    fn fault(&self, fault: &str) {
        fs::write(self.path("fault"), fault).unwrap();
    }

    fn container(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path("container")).unwrap()).unwrap()
    }

    fn edit(&self, update: impl FnOnce(&mut Value)) {
        let mut container = self.container();
        update(&mut container);
        fs::write(
            self.path("container"),
            serde_json::to_vec(&container).unwrap(),
        )
        .unwrap();
    }

    fn events(&self, action: &str) -> Vec<Vec<String>> {
        let file = self.path("events");
        if !file.exists() {
            return vec![];
        }
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|entry| entry["action"] == action)
            .map(|entry| serde_json::from_value(entry["args"].clone()).unwrap())
            .collect()
    }

    fn count(&self, action: &str) -> usize {
        self.events(action).len()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        command
            .current_dir(self.dir.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("TOKIO_WORKER_THREADS", "2")
            .env("AW_GATEWAY_FIXTURE_ROOT", self.dir.path())
            .env("AW_GATEWAY_FIXTURE_RUNTIME", self.kind)
            .env("AW_GATEWAY_FIXTURE_RESOURCES", "1")
            .env("AW_GATEWAY_STATE_HOME", self.path("state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.path("cfg"))
            .env("AW_GATEWAY_TEST_HOME", self.path("home"))
            .env("AW_GATEWAY_CONFIG", self.path("gateway.toml"))
            .args(args);
        command
    }

    #[track_caller]
    fn cli(&self, args: &[&str]) -> Assert {
        let result = assert_cmd::Command::from_std(self.command(args))
            .timeout(Duration::from_secs(15))
            .assert();
        let output = result.get_output();
        assert!(
            output.status.code().is_some(),
            "gateway timed out or died: {result}"
        );
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !text.contains("private-canary") && !text.contains("Traceback"),
                "{result}"
            );
        }
        result
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        let result = self.cli(&[args, &["--json"]].concat()).success();
        serde_json::from_slice(&result.get_output().stdout).unwrap_or_else(|_| panic!("{result}"))
    }

    #[track_caller]
    fn inventory(&self) -> Value {
        let before = self.count("inspect");
        let rows = self.json(&["status", "--all"]);
        assert_eq!(
            self.count("inspect"),
            before,
            "inventory must use list labels"
        );
        assert_eq!(rows.as_array().unwrap().len(), 1);
        rows[0].clone()
    }
}

#[track_caller]
fn selected(item: &Value) {
    assert_eq!(
        item["resources"],
        json!({"cpu_limit":1.25,"memory_limit_mib":512})
    );
    assert_eq!(item["target_vars"], json!({"cores":"1.25"}));
}

#[track_caller]
fn no_plan(item: &Value) {
    assert!(item.get("resources").is_none(), "{item}");
    assert!(item.get("target_vars").is_none(), "{item}");
}
