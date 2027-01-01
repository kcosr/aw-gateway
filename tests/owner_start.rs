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
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("aw-gateway"));
        cmd.timeout(Duration::from_secs(10))
            .env_clear()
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
