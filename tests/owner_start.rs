//! Exercise the owner-only CLI with a stopped, swapped or delayed Podman guest.
#![cfg(target_os = "linux")]

use assert_cmd::Command;
use aw_gateway::paths::UserContext;
use predicates::str::contains;
use serde_json::Value;
use std::{fs, path::PathBuf, time::Duration};
use tempfile::TempDir;

const RUNTIME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/owner-start-runtime.py"
);
const OWNER: &[&str] = &["owner", "sandbox", "--session-id", "abc123"];

struct Fixture(TempDir);

impl Fixture {
    fn new(case: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display();
        let sample = include_str!("../examples/podman/gateway-owner.toml")
            .replace(
                "type = \"podman\"",
                &format!("type = \"podman\"\nprogram = \"{RUNTIME}\""),
            )
            .replace(".cache/aw-gateway", &format!("{root}/aw-gateway"))
            .replace("/run/user/{uid}/aw-owner", &format!("{root}/ctl"))
            .replace("cleanup = \"always\"", "cleanup = \"never\"");
        fs::write(dir.path().join("gateway.toml"), sample).unwrap();
        fs::write(dir.path().join("case"), case).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.path().join(file)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::from_std(self.process(args));
        cmd.timeout(Duration::from_secs(10));
        cmd
    }

    fn process(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("AW_GATEWAY_FIXTURE_ROOT", self.0.path())
            .env("AW_GATEWAY_FIXTURE_RUNTIME", "podman")
            .env("AW_GATEWAY_CONFIG", self.path("gateway.toml"))
            .env("AW_GATEWAY_STATE_HOME", self.path("state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.path("cfg"))
            .args(args);
        cmd
    }

    fn record(&self) -> PathBuf {
        self.path(&fs::read_to_string(self.path("record")).expect("expected podman create"))
    }

    fn read_record(&self) -> Value {
        serde_json::from_slice(&fs::read(self.record()).unwrap()).unwrap()
    }
}

fn non_root() -> bool {
    let user = UserContext::current().unwrap();
    user.uid != 0 && user.gid != 0
}

#[test]
fn owner_pins_the_created_id_before_start_and_rolls_back_a_stopped_guest() {
    if !non_root() {
        return;
    }
    let dir = Fixture::new("stopped");
    dir.command(OWNER)
        .assert()
        .failure()
        .stderr(contains("owner container is not running after start"));
    assert!(dir.path("start").exists());
    assert!(!dir.record().exists());
    assert!(!dir.path("container").exists());
}

#[test]
fn owner_refuses_an_unverified_guest_or_an_invalid_record_before_start() {
    if !non_root() {
        return;
    }
    for case in [
        "absent",
        "short-id",
        "wrong-id",
        "wrong-label",
        "bad-record",
    ] {
        let dir = Fixture::new(case);
        dir.command(OWNER).assert().failure();
        assert!(dir.record().exists(), "{case}");
        assert!(!dir.path("start").exists(), "{case}");
        assert_eq!(dir.path("container").exists(), case != "absent", "{case}");
    }
}

#[test]
fn killing_the_owner_before_or_after_pinning_requires_recovery() {
    if !non_root() {
        return;
    }
    for step in ["kill-create", "kill-start"] {
        let dir = Fixture::new(step);
        let mut owner = dir.process(OWNER).spawn().unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !dir.path("paused").exists() && std::time::Instant::now() < until {
            assert!(
                owner.try_wait().unwrap().is_none(),
                "owner exited before {step}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert!(dir.path("paused").exists(), "did not reach {step}");
        assert_eq!(
            dir.read_record()["runtime_id"].is_string(),
            step == "kill-start"
        );
        dir.command(OWNER).assert().failure();
        dir.command(&["reconcile", "sandbox"]).assert().success();
        assert!(!dir.record().exists());
        assert!(!dir.path("container").exists());
    }
}

#[test]
fn owner_requires_a_verified_free_mount_across_contexts_and_symlinks() {
    if !non_root() {
        return;
    }
    for (case, reason) in [
        ("mounted", "workspace is already mounted"),
        ("stopping", "workspace is already mounted"),
        (
            "list-unavailable",
            "could not verify active workspace mounts",
        ),
    ] {
        let dir = Fixture::new(case);
        fs::create_dir_all(dir.path("aw-gateway")).unwrap();
        std::os::unix::fs::symlink(dir.path("aw-gateway"), dir.path("alias")).unwrap();
        dir.command(OWNER)
            .assert()
            .failure()
            .stderr(contains(reason));
        assert!(!dir.path("record").exists());
    }
}

#[test]
fn late_create_holds_the_workspace_until_reconciled_and_never_starts() {
    if !non_root() {
        return;
    }
    let dir = Fixture::new("late");
    dir.command(OWNER)
        .assert()
        .failure()
        .stderr(contains("podman create failed"));
    assert!(dir.read_record()["runtime_id"].is_null());
    let config = dir.path("gateway.toml");
    let sample = fs::read_to_string(&config).unwrap();
    let (ordinary, _) = sample
        .split_once("[targets.sandbox.owner_profiles")
        .unwrap();
    let ordinary = ordinary
        .split_once("[targets.sandbox]")
        .unwrap()
        .1
        .replacen("sandbox-{session_id}", "other-{session_id}", 1)
        .replace("{container_name}", "{runtime_id}")
        .replace("cleanup = \"never\"", "cleanup = \"always\"");
    fs::write(&config, format!("{sample}\n[targets.ordinary]\n{ordinary}")).unwrap();
    dir.command(&["up", "ordinary", "--session-id", "abc123"])
        .assert()
        .failure()
        .stderr(contains("previous workspace owner still needs cleanup"));
    let sentinel = dir.path("aw-gateway/sandbox-abc123/held");
    fs::write(&sentinel, "live").unwrap();
    dir.command(&["remove", "ordinary", "--session-id", "abc123"])
        .assert()
        .failure()
        .stderr(contains("previous workspace owner still needs cleanup"));
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "live");
    fs::write(config, sample).unwrap();
    dir.command(&["reconcile", "sandbox"]).assert().failure();
    dir.command(OWNER)
        .assert()
        .failure()
        .stderr(contains("previous workspace owner still needs cleanup"));
    fs::rename(dir.path("late"), dir.path("container")).unwrap();
    dir.command(&["reconcile", "sandbox"]).assert().success();
    assert!(!dir.path("start").exists());
    assert!(!dir.record().exists());
    assert!(!dir.path("container").exists());
}

#[test]
fn rollback_can_finish_after_an_interrupted_remove() {
    if !non_root() {
        return;
    }
    let dir = Fixture::new("lost-rm");
    dir.command(OWNER)
        .assert()
        .failure()
        .stderr(contains("owner container is not running after start"));
    assert_eq!(dir.read_record()["stage"], "removing");
    assert!(!dir.path("container").exists());
    dir.command(&["reconcile", "sandbox"]).assert().success();
    assert!(!dir.record().exists());
}
