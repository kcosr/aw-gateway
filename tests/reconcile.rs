//! Crash a real Gateway CLI at a known runtime call. No container engine is needed.
#[path = "reconcile/agent.rs"]
mod agent;
use assert_cmd::assert::OutputAssertExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const RUNTIME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/reconcile-runtime.py"
);

fn session_args(action: &str) -> [&str; 6] {
    let name = if action == "launch" { "hold" } else { "worker" };
    [
        "--context",
        "boot=first",
        action,
        name,
        "--session-id",
        "job",
    ]
}

struct Fixture {
    dir: TempDir,
    kind: &'static str,
}

// A failed assertion must also terminate test-owned launchers and writers.
struct ChildGuard(Child);

impl ChildGuard {
    fn wait_until(&mut self, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert_eq!(self.0.try_wait().unwrap(), None, "launch exited early");
            assert!(
                Instant::now() < deadline,
                "launcher did not reach expected state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new(kind: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = match kind {
            "docker" => r#"docker_host = "unix:///unused/test.sock""#,
            "colima" => r#"profile = "reconcile""#,
            "podman" => "",
            _ => unreachable!(),
        };
        fs::write(
            dir.path().join("gateway.toml"),
            format!(
                r#"
schema_version = "1"
default_target = "worker"
context_vars.boot.required = true
logging.console = false
[runtime]
type = "{kind}"
program = "{RUNTIME}"
{endpoint}
[target_defaults]
mode = "ephemeral"
stop_when_idle = true
remove_on_stop = true
access.method = "runtime_exec"
container_agent.enabled = false
workspace.path = "{root}/aw-gateway/{{target}}-{{session_id}}-{{context.boot}}"
workspace.cleanup = "always"
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
idle_cleanup.idle_grace = "0s"
idle_cleanup.shutdown_timeout = "7s"
[targets.worker]
image = "test/worker"
ephemeral_name = "worker-{{session_id}}-{{context.boot}}"
[targets.other]
image = "test/other"
ephemeral_name = "other-{{session_id}}-{{context.boot}}"
[launches.hold]
target = "worker"
command = ["hold-session"]
"#,
                root = dir.path().display(),
            ),
        )
        .unwrap();
        Self { dir, kind }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.path().join(file)
    }

    fn change(&self, from: &str, to: &str) {
        let path = self.path("gateway.toml");
        let config = fs::read_to_string(&path).unwrap();
        assert!(config.contains(from));
        fs::write(path, config.replace(from, to)).unwrap();
    }

    fn mount_state_parent(&self) {
        self.change(
            "[launches.hold]",
            &format!(
                r#"
[[targets.worker.container_mounts]]
source = "{}"
target = "/extra"
mode = "ro"
[launches.hold]"#,
                self.dir.path().display()
            ),
        );
    }

    fn command(&self) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("AW_GATEWAY_FIXTURE_ROOT", self.dir.path())
            .env("AW_GATEWAY_FIXTURE_RUNTIME", self.kind)
            .env("AW_GATEWAY_STATE_HOME", self.path("state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.path("cfg"))
            .env("AW_GATEWAY_TEST_HOME", self.path("home"))
            .env("AW_GATEWAY_CONFIG", self.path("gateway.toml"));
        command
    }

    fn launch(&self) -> ChildGuard {
        let mut child = ChildGuard(self.command().args(session_args("launch")).spawn().unwrap());
        let ready = self.path(&format!("ready-{}", child.0.id()));
        child.wait_until(|| ready.exists());
        child
    }

    fn short_run(&self) -> Command {
        let mut command = self.command();
        command.args(session_args("run")).args(["--", "complete"]);
        command
    }

    fn json_command(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        assert_cmd::Command::from_std(self.command())
            .timeout(Duration::from_secs(10))
            .args(args)
            .arg("--json")
            .assert()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.json_command(args).success().get_output().stdout).unwrap()
    }

    fn target(&self, action: &str) -> Value {
        self.json(&session_args(action))
    }

    fn reconcile(&self) -> Value {
        self.json(&["reconcile", "worker"])["results"].clone()
    }

    fn error(&self) {
        let result = self.json_command(&["reconcile", "--all"]).failure();
        let output: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(output["results"][0]["decision"], "error", "{output}");
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    files
}

#[test]
fn interrupted_launch_is_reconciled_once_by_instance_id() {
    for kind in [
        #[cfg(target_os = "linux")]
        "podman",
        "docker",
        "colima",
    ] {
        let fixture = Fixture::new(kind);
        fixture.target("up");
        let warm = fixture.target("status");
        assert_eq!(warm["active_sessions"], 0);
        assert_eq!(fixture.reconcile(), json!([]));
        let session = fixture.launch();
        assert_eq!(fixture.target("status")["active_sessions"], 1);
        let retained = fixture.path("aw-gateway/worker-job-first/retained");
        let mut writer = ChildGuard(
            Command::new(RUNTIME)
                .arg("writer")
                .current_dir(fixture.dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut append = |byte| {
            writer.0.stdin.as_mut().unwrap().write_all(&[byte]).unwrap();
            let mut reply = [0];
            writer
                .0
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut reply)
                .unwrap();
            reply[0]
        };
        assert_eq!(append(b'a'), b'+');
        drop(session);
        assert_eq!(fixture.target("status"), warm);
        assert_eq!(fixture.target("status"), warm);

        // Neither the required context nor a session id is supplied by the sweep.
        let state = fixture.path("state");
        let before = snapshot(&state);
        let preview = fixture.json(&["reconcile", "--all", "--dry-run"]);
        assert_eq!(preview["dry_run"], true);
        let item = &preview["results"][0];
        assert_eq!(item["target"], "worker");
        assert_eq!(item["session_id"], "job");
        assert_eq!(item["container"], "worker-job-first");
        assert_eq!(item["decision"], "would_remove", "{preview}");
        assert_eq!(snapshot(&state), before);
        assert!(!fixture.path("actions").exists());

        assert_eq!(
            append(b'b'),
            b'+',
            "writer should survive launcher death and preview"
        );
        let result = fixture.reconcile();
        assert_eq!(result[0]["decision"], "removed", "{result}");
        assert_eq!(result[0]["stopped"], true);
        assert_eq!(result[0]["removed"], true);
        assert_eq!(result[0]["workspace_action"], "deferred");
        assert!(!fixture.path("container").exists());
        assert_eq!(append(b'c'), b'-', "write after teardown");
        assert_eq!(fs::read(retained).unwrap(), b"ab");
        assert_eq!(fixture.reconcile(), json!([]));
        let id = "a".repeat(64);
        assert_eq!(
            fs::read_to_string(fixture.path("actions")).unwrap(),
            format!("stop -t 7 {id}\nrm {id}\n")
        );
    }
}

#[test]
fn reconcile_requires_explicit_scope_and_honors_target_selection() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    for args in [&[][..], &["worker", "--all"], &["unknown"]] {
        fixture
            .command()
            .arg("reconcile")
            .args(args)
            .assert()
            .failure();
    }
    let copied = fixture.path("copy.toml");
    fs::copy(fixture.path("gateway.toml"), &copied).unwrap();
    let isolated = fixture.json(&["--config", copied.to_str().unwrap(), "reconcile", "--all"]);
    assert_eq!(isolated["results"], json!([]));
    fixture
        .command()
        .env("AW_GATEWAY_STATE_HOME", fixture.path("other-state"))
        .args(session_args("up"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("state directory"));
    let foreign = fixture.json(&["--context", "boot=second", "reconcile", "--all"]);
    assert_eq!(foreign["results"], json!([]));
    let other = fixture.json(&["reconcile", "other"]);
    assert_eq!(other["results"], json!([]));
    assert!(!fixture.path("actions").exists());
    let all = fixture.json(&["reconcile", "--all"]);
    assert_eq!(all["results"][0]["decision"], "removed", "{all}");
}

#[test]
fn up_during_live_use_does_not_disarm_cleanup_and_missing_markers_do_not_allow_it() {
    let fixture = Fixture::new("docker");
    let first = fixture.launch();
    let second = fixture.launch();
    assert_eq!(fixture.target("up")["container"], "worker-job-first");
    drop(first);
    assert_eq!(fixture.target("status")["active_sessions"], 1);
    for path in snapshot(&fixture.path("aw-gateway")).keys() {
        if path.parent().unwrap().ends_with("sessions") {
            fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(fixture.target("status")["active_sessions"], 0);
    assert_eq!(fixture.reconcile()[0]["reason"], "active");
    assert!(!fixture.path("actions").exists());
    drop(second);
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
}

#[test]
fn grace_is_nonblocking_and_a_later_warmup_cancels_it() {
    let fixture = Fixture::new("docker");
    fixture.change("\"0s\"", "\"1m\"");
    drop(fixture.launch());
    let before = snapshot(&fixture.path("state"));
    let preview = fixture.json(&["reconcile", "worker", "--dry-run"]);
    assert_eq!(preview["results"][0]["decision"], "deferred");
    assert_eq!(snapshot(&fixture.path("state")), before);
    let pending = fixture.reconcile();
    assert_eq!(pending[0]["reason"], "idle_grace");
    assert!(pending[0]["grace_remaining_ms"].as_u64().unwrap() > 0);
    fixture.target("up");
    assert_eq!(fixture.reconcile(), json!([]));
    assert!(!fixture.path("actions").exists());
}

#[test]
fn interrupted_creation_can_appear_after_a_negative_inspection() {
    let fixture = Fixture::new("docker");
    fs::write(fixture.path("delay"), "").unwrap();
    let pending = fixture.launch();
    assert_eq!(fixture.reconcile()[0]["reason"], "busy");
    drop(pending);
    fixture.error();
    assert!(!fixture.path("actions").exists());
    fs::rename(fixture.path("late"), fixture.path("container")).unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
}

#[test]
fn a_signalled_runtime_client_leaves_the_start_pending_for_late_creation() {
    let fixture = Fixture::new("docker");
    fs::write(fixture.path("signal-run"), "").unwrap();
    fixture.short_run().assert().failure();
    let workspace = fixture.path("aw-gateway/worker-job-first");
    assert!(workspace.is_dir());
    fixture.error();
    assert!(!fixture.path("actions").exists());
    fs::rename(fixture.path("late"), fixture.path("container")).unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
    assert!(workspace.is_dir());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn interrupted_create_can_be_removed_without_issuing_a_stop() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    let path = fixture.path("container");
    let mut created: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    created["State"] = json!({"Status":"created", "Running":false});
    fs::write(&path, created.to_string()).unwrap();
    let report = fixture.reconcile();
    assert_eq!(report[0]["removed"], true);
    assert_eq!(report[0]["stopped"], false);
    assert_eq!(
        fs::read_to_string(fixture.path("actions")).unwrap(),
        format!("rm {}\n", "a".repeat(64))
    );
}

#[test]
fn replacement_and_paused_instances_block_action_and_failed_removal_can_be_retried() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    let path = fixture.path("container");
    let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut modified = original.clone();
    modified["Id"] = Value::String("b".repeat(64));
    fs::write(&path, modified.to_string()).unwrap();
    fixture.error();
    modified = original.clone();
    modified["State"] = json!({"Status":"paused", "Running":false});
    fs::write(&path, modified.to_string()).unwrap();
    fixture.error();
    assert!(!fixture.path("actions").exists());
    fs::write(&path, original.to_string()).unwrap();
    fs::write(fixture.path("fail-rm"), "").unwrap();
    fixture.error();
    fs::remove_file(fixture.path("fail-rm")).unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
    assert_eq!(
        fs::read_to_string(fixture.path("actions"))
            .unwrap()
            .matches("stop ")
            .count(),
        1
    );
}

#[test]
fn preservation_errors_fail_closed_and_config_changes_cannot_authorize_removal() {
    let fixture = Fixture::new("docker");
    fixture.change("remove_on_stop = true", "remove_on_stop = false");
    fixture.change(
        "workspace.cleanup = \"always\"",
        "workspace.cleanup = \"never\"\nidle_cleanup.preserve_processes = [\"editor\"]",
    );
    drop(fixture.launch());
    fixture.change("remove_on_stop = false", "remove_on_stop = true");
    let probe = fixture.path("probe");
    for code in ["1", "125", "127"] {
        fs::write(&probe, code).unwrap();
        fixture.error();
    }
    fs::write(&probe, "present").unwrap();
    assert_eq!(fixture.reconcile()[0]["reason"], "preserve_process");
    assert!(!fixture.path("actions").exists());
    fs::write(&probe, "absent").unwrap();
    let preview = fixture.json(&["reconcile", "worker", "--dry-run"]);
    assert_eq!(preview["results"][0]["decision"], "would_stop");
    assert!(!fixture.path("actions").exists());
    assert_eq!(fixture.reconcile()[0]["decision"], "stopped");
    assert!(fixture.path("container").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn failed_readiness_on_a_warm_instance_leaves_it_untouched() {
    let fixture = Fixture::new("docker");
    fixture.target("up");
    fixture.change(
        "[launches.hold]",
        r#"
[[targets.worker.host_steps]]
name = "admit"
command = ["/bin/sh", "-c", "exit 1"]
[launches.hold]"#,
    );
    fixture
        .command()
        .args(session_args("launch"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("admit"));
    assert_eq!(fixture.reconcile(), json!([]));
    assert!(fixture.path("aw-gateway/worker-job-first").is_dir());
    assert_eq!(fixture.target("status")["status"], "container-running");
    assert!(!fixture.path("actions").exists());
}

#[test]
fn pre_stop_runs_only_on_apply_and_must_succeed() {
    let fixture = Fixture::new("docker");
    fixture.change(
        "[launches.hold]",
        r#"
[[targets.worker.lifecycle_steps]]
phase = "pre_stop"
name = "check"
command = ["/bin/sh", "-c", 'touch "$1/checked" && test -f "$1/allowed"', "sh", "{workspace}"]
[launches.hold]"#,
    );
    drop(fixture.launch());
    let workspace = fixture.path("aw-gateway/worker-job-first");
    fixture.json(&["reconcile", "--all", "--dry-run"]);
    assert!(!workspace.join("checked").exists());
    fixture.error();
    assert!(workspace.join("checked").is_file());
    assert!(!fixture.path("actions").exists());
    fs::write(workspace.join("allowed"), "").unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
}

#[test]
fn normal_exit_finishes_cleanup_and_retires_the_record() {
    let fixture = Fixture::new("docker");
    fixture.target("up");
    assert!(fixture.path("aw-gateway/worker-job-first").is_dir());
    fixture.short_run().assert().success();
    assert!(!fixture.path("container").exists());
    assert!(!fixture.path("aw-gateway/worker-job-first").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn interrupted_normal_grace_is_resumed_without_resetting_its_start() {
    let fixture = Fixture::new("docker");
    fixture.change("\"0s\"", "\"1m\"");
    let mut owner = ChildGuard(fixture.short_run().spawn().unwrap());
    owner.wait_until(|| {
        fixture.json(&["reconcile", "worker", "--dry-run"])["results"][0]["decision"] == "deferred"
    });
    assert_eq!(fixture.target("status")["active_sessions"], 0);
    let before = snapshot(&fixture.path("state"));
    drop(owner);
    assert_eq!(fixture.reconcile()[0]["reason"], "idle_grace");
    assert_eq!(snapshot(&fixture.path("state")), before);
    assert!(!fixture.path("actions").exists());
}

#[test]
fn required_post_stop_failure_retries_with_or_without_removal() {
    for remove in [true, false] {
        let fixture = Fixture::new("docker");
        if !remove {
            fixture.change("remove_on_stop = true", "remove_on_stop = false");
        }
        fixture.change(
            "[launches.hold]",
            r#"
[[targets.worker.lifecycle_steps]]
phase = "post_stop"
name = "notify"
command = ["/bin/sh", "-c", 'test -f "$1/allowed" && touch "$1/done"', "sh", "{workspace}"]
[launches.hold]"#,
        );
        drop(fixture.launch());
        let workspace = fixture.path("aw-gateway/worker-job-first");
        fixture.error();
        assert_eq!(fixture.path("container").exists(), !remove);
        fs::write(workspace.join("allowed"), "").unwrap();
        let preview = fixture.json(&["reconcile", "worker", "--dry-run"]);
        assert_eq!(preview["results"][0]["decision"], "would_finish_post_stop");
        assert_eq!(preview["results"][0]["workspace_action"], "deferred");
        assert!(!workspace.join("done").exists());
        assert_eq!(fixture.reconcile()[0]["workspace_action"], "deferred");
        assert!(workspace.join("done").is_file());
        assert_eq!(fixture.reconcile(), json!([]));
    }
}

#[test]
fn a_post_stop_retry_does_not_reuse_the_former_pid() {
    let fixture = Fixture::new("docker");
    fixture.change("[launches.hold]", r#"
[[targets.worker.lifecycle_steps]]
phase = "post_stop"
name = "notify"
command = ["/bin/sh", "-c", 'echo "$1" >> "$2/pids"; exit 1', "sh", "{container_pid}", "{workspace}"]
[launches.hold]"#);
    drop(fixture.launch());
    fixture.error();
    let retry = fixture.json_command(&["reconcile", "worker"]).failure();
    let output: Value = serde_json::from_slice(&retry.get_output().stdout).unwrap();
    assert!(
        output["results"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("stale {container_pid}")
    );
    assert_eq!(
        fs::read_to_string(fixture.path("aw-gateway/worker-job-first/pids")).unwrap(),
        "1234\n"
    );
    fixture
        .command()
        .args(session_args("remove"))
        .assert()
        .success();
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn disabled_policy_and_changed_endpoint_preserve_the_queued_instance() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    fixture.change(
        "workspace.cleanup = \"always\"",
        "workspace.cleanup = \"never\"",
    );
    fixture.change("action = \"exit_container\"", "action = \"none\"");
    assert_eq!(fixture.reconcile()[0]["reason"], "policy");
    fixture.change("action = \"none\"", "action = \"exit_container\"");
    fixture.change("unix:///unused/test.sock", "unix:///other/daemon.sock");
    fixture.error();
    assert!(!fixture.path("actions").exists());
    fixture.change("unix:///other/daemon.sock", "unix:///unused/test.sock");
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
}

#[test]
fn explicit_remove_can_retire_an_absent_instance_or_unfinished_creation() {
    for pending in [true, false] {
        let fixture = Fixture::new("docker");
        if pending {
            fs::write(fixture.path("delay"), "").unwrap();
        }
        drop(fixture.launch());
        if !pending {
            fs::remove_file(fixture.path("container")).unwrap();
        }
        fixture.error();
        fixture
            .command()
            .args(session_args("remove"))
            .assert()
            .success();
        assert_eq!(fixture.reconcile(), json!([]));
        assert!(!fixture.path("actions").exists());
    }
}

#[test]
fn a_verified_replacement_retires_only_the_old_record() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    let path = fixture.path("container");
    let mut replacement: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    replacement["Id"] = json!("b".repeat(64));
    replacement["Config"]["Labels"]["io.aw-gateway.creation_id"] = json!("c".repeat(64));
    fs::write(&path, replacement.to_string()).unwrap();
    assert_eq!(fixture.reconcile()[0]["reason"], "superseded");
    assert_eq!(fixture.reconcile(), json!([]));
    assert!(path.exists());
    assert!(!fixture.path("actions").exists());
}

#[test]
fn rejected_creation_retires_the_record_and_applies_only_failure_cleanup() {
    for kind in [
        #[cfg(target_os = "linux")]
        "podman",
        "docker",
        "colima",
    ] {
        for cleanup in ["always", "never", "success"] {
            let fixture = Fixture::new(kind);
            fixture.change("\"always\"", &format!("\"{cleanup}\""));
            fs::write(fixture.path("reject-run"), "").unwrap();
            fixture
                .short_run()
                .assert()
                .failure()
                .stderr(predicates::str::contains("image not found"));
            assert_eq!(
                fixture.path("aw-gateway/worker-job-first").exists(),
                cleanup != "always"
            );
            assert_eq!(fixture.reconcile(), json!([]));
            assert!(!fixture.path("actions").exists());
        }
    }
}

#[test]
fn another_context_cannot_clean_a_live_workspace_even_without_guest_markers() {
    let fixture = Fixture::new("docker");
    fixture.change(
        "aw-gateway/{target}-{session_id}-{context.boot}",
        "aw-gateway/{target}-{session_id}",
    );
    let mut first = fixture.launch();
    let retained = fixture.path("aw-gateway/worker-job/retained");
    fs::write(&retained, "still in use").unwrap();
    let second = fixture.path("second");
    fs::create_dir(&second).unwrap();
    let run_second = || {
        let mut args = session_args("run");
        args[1] = "boot=second";
        fixture
            .command()
            .env("AW_GATEWAY_FIXTURE_ROOT", &second)
            .args(args)
            .args(["--", "complete"])
            .assert()
    };
    let hook = r#"
[[targets.worker.lifecycle_steps]]
phase = "pre_start"
name = "gate"
command = ["/bin/false"]
[launches.hold]"#;
    fixture.change("[launches.hold]", hook);
    run_second()
        .failure()
        .stderr(predicates::str::contains("gate"));
    assert_eq!(fs::read_to_string(&retained).unwrap(), "still in use");
    fixture.change(hook, "[launches.hold]");
    // The first context's marker protects its workspace. The second
    // container should still finish its own idle cleanup immediately.
    run_second().success();
    assert!(!second.join("container").exists());
    assert_eq!(fs::read_to_string(&retained).unwrap(), "still in use");
    for path in snapshot(&fixture.path("aw-gateway")).keys() {
        if path.parent().unwrap().ends_with("sessions") {
            fs::remove_file(path).unwrap();
        }
    }
    fs::write(second.join("reject-run"), "").unwrap();
    run_second()
        .failure()
        .stderr(predicates::str::contains("image not found"));
    assert_eq!(fs::read_to_string(&retained).unwrap(), "still in use");
    fs::remove_file(second.join("reject-run")).unwrap();
    run_second().success();
    assert_eq!(fs::read_to_string(&retained).unwrap(), "still in use");
    assert!(!second.join("container").exists());
    assert!(first.0.try_wait().unwrap().is_none());
    fs::write(fixture.path("release"), "").unwrap();
    assert!(first.0.wait().unwrap().success());
    assert!(!retained.parent().unwrap().exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn pre_start_failure_only_cleans_a_fresh_workspace() {
    let fixture = Fixture::new("docker");
    fixture.change(
        "[launches.hold]",
        r#"
[[targets.worker.lifecycle_steps]]
phase = "pre_start"
name = "prepare"
command = ["/bin/false"]
[launches.hold]"#,
    );
    fixture
        .short_run()
        .assert()
        .failure()
        .stderr(predicates::str::contains("prepare"));
    assert!(!fixture.path("aw-gateway/worker-job-first").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn stopping_a_warm_container_from_another_config_needs_no_recovery_record() {
    let fixture = Fixture::new("docker");
    fixture.target("up");
    let copy = fixture.path("copy.toml");
    fs::copy(fixture.path("gateway.toml"), &copy).unwrap();
    fixture
        .command()
        .arg("--config")
        .arg(copy)
        .args(session_args("stop"))
        .assert()
        .success();
    assert!(!fixture.path("container").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn a_failed_fresh_start_removes_its_workspace_after_confirmed_rollback() {
    for tracked in [true, false] {
        let fixture = Fixture::new("docker");
        if !tracked {
            fixture.mount_state_parent();
        }
        fixture.change(
            "[launches.hold]",
            r#"
[[targets.worker.host_steps]]
name = "admit"
command = ["/bin/sh", "-c", "exit 1"]
[launches.hold]"#,
        );
        fixture
            .command()
            .args(session_args("launch"))
            .assert()
            .failure()
            .stderr(predicates::str::contains("admit"));
        assert!(!fixture.path("container").exists());
        assert!(!fixture.path("aw-gateway/worker-job-first").exists());
        assert_eq!(fixture.reconcile(), json!([]));
    }
}

#[test]
fn runtime_auto_removal_after_verified_stop_is_successful() {
    for crash in [true, false] {
        let fixture = Fixture::new("docker");
        fixture.change(
            "[targets.worker]",
            "[targets.worker]\nruntime.extra_run_args = [\"--rm\"]",
        );
        if crash {
            drop(fixture.launch());
            let result = fixture.reconcile();
            assert_eq!(result[0]["stopped"], true);
            assert_eq!(result[0]["removed"], true);
        } else {
            fixture.short_run().assert().success();
        }
        assert!(!fixture.path("container").exists());
        assert_eq!(fixture.path("aw-gateway/worker-job-first").exists(), crash);
        assert_eq!(fixture.reconcile(), json!([]));
        assert_eq!(
            fs::read_to_string(fixture.path("actions")).unwrap(),
            format!("stop -t 7 {}\n", "a".repeat(64))
        );
    }
}

#[test]
fn explicit_stop_can_retire_the_instance_after_a_workspace_layout_change() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    fixture.change(
        "workspace.cleanup =",
        "workspace.container_path = \"/work\"\nworkspace.cleanup =",
    );
    fixture
        .command()
        .args(session_args("stop"))
        .assert()
        .success();
    assert!(!fixture.path("container").exists());
    assert!(fixture.path("aw-gateway/worker-job-first").is_dir());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn stop_while_a_session_exits_keeps_its_normal_workspace_policy() {
    let fixture = Fixture::new("docker");
    let mut owner = fixture.launch();
    fixture
        .command()
        .args(session_args("stop"))
        .assert()
        .success();
    assert!(!fixture.path("container").exists());
    assert!(fixture.path("aw-gateway/worker-job-first").exists());
    assert_eq!(fixture.reconcile()[0]["reason"], "active");
    fs::write(fixture.path("release"), "").unwrap();
    assert!(owner.0.wait().unwrap().success());
    assert!(!fixture.path("aw-gateway/worker-job-first").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn changing_a_config_symlink_keeps_the_same_scope() {
    let fixture = Fixture::new("docker");
    let path = fixture.path("gateway.toml");
    fs::rename(&path, fixture.path("first")).unwrap();
    fs::copy(fixture.path("first"), fixture.path("second")).unwrap();
    std::os::unix::fs::symlink("first", &path).unwrap();
    drop(fixture.launch());
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("second", &path).unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
}

#[test]
fn untrusted_marker_data_cannot_hold_an_abandoned_guest_open() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    let (path, bytes) = snapshot(&fixture.path("aw-gateway"))
        .into_iter()
        .find(|(path, _)| path.parent().unwrap().ends_with("sessions"))
        .unwrap();
    let mut marker: Value = serde_json::from_slice(&bytes).unwrap();
    marker["gateway_pid"] = json!(0);
    fs::write(&path, marker.to_string()).unwrap();
    fs::write(path.with_file_name("broken.json"), "{").unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
    assert!(path.exists());
}

#[test]
fn replacing_a_marker_ancestor_with_a_file_cannot_block_recovery() {
    let fixture = Fixture::new("docker");
    drop(fixture.launch());
    let parent = fixture.path("aw-gateway/worker-job-first/.aw-gateway/sessions");
    fs::remove_dir_all(&parent).unwrap();
    fs::write(&parent, "guest data").unwrap();
    assert_eq!(fixture.reconcile()[0]["decision"], "removed");
    assert_eq!(fs::read_to_string(&parent).unwrap(), "guest data");
}

#[test]
fn a_signalled_client_rolls_back_a_visible_untracked_guest() {
    let fixture = Fixture::new("docker");
    fixture.mount_state_parent();
    fs::write(fixture.path("signal-run"), "created").unwrap();
    fixture.short_run().assert().failure();
    assert!(!fixture.path("container").exists());
    assert!(!fixture.path("aw-gateway/worker-job-first").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn an_untracked_session_exit_preserves_port_state_for_another_holder() {
    let fixture = Fixture::new("docker");
    fixture.mount_state_parent();
    let mut owner = fixture.launch();
    let port =
        fixture.path("aw-gateway/worker-job-first/.aw-gateway/sessions/job/published-ssh-port");
    fs::write(&port, "40222\n").unwrap();
    fixture.short_run().assert().success();
    assert!(fixture.path("container").exists());
    assert_eq!(fs::read_to_string(&port).unwrap(), "40222\n");
    fs::write(fixture.path("release"), "").unwrap();
    assert!(owner.0.wait().unwrap().success());
    assert!(!port.exists());
    assert!(!fixture.path("container").exists());
}

#[test]
fn a_guest_mount_containing_host_state_disables_tracking_without_blocking_start() {
    let fixture = Fixture::new("docker");
    fixture.mount_state_parent();
    drop(fixture.launch());
    assert!(fixture.path("container").exists());
    assert_eq!(fixture.reconcile(), json!([]));
}

#[test]
fn up_refuses_removing_container_and_starts_created_or_initialized_by_id() {
    let fixture = Fixture::new("docker");
    fixture.target("up");
    let mut container: Value =
        serde_json::from_str(&fs::read_to_string(fixture.path("container")).unwrap()).unwrap();
    let cid = container["Id"].as_str().unwrap().to_owned();

    // Refuse restart when container is being removed; do not invoke start.
    container["State"] = json!({"Status": "removing", "Running": false, "Pid": 0});
    fs::write(fixture.path("container"), container.to_string()).unwrap();
    fixture
        .command()
        .args(session_args("up"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("currently being removed"));
    assert!(!fixture.path("actions").exists());

    // Preserve other valid non-running states (created and Podman's initialized),
    // targeting the inspected full instance ID.
    for status in ["created", "initialized"] {
        let _ = fs::remove_file(fixture.path("actions"));
        container["State"] = json!({"Status": status, "Running": false, "Pid": 0});
        fs::write(fixture.path("container"), container.to_string()).unwrap();
        fixture.target("up");
        assert_eq!(
            fs::read_to_string(fixture.path("actions")).unwrap(),
            format!("start {cid}\n"),
            "status={status}"
        );
    }

    // Explicit remove targets the inspected full ID for stop and rm.
    let _ = fs::remove_file(fixture.path("actions"));
    fixture
        .command()
        .args(session_args("remove"))
        .assert()
        .success();
    assert!(!fixture.path("container").exists());
    assert_eq!(
        fs::read_to_string(fixture.path("actions")).unwrap(),
        format!("stop {cid}\nrm {cid}\n")
    );
}
