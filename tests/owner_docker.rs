//! Exercise the owner-only CLI against a native Docker engine fixture.
//! The fixture never runs an agent, so a started guest stays stopped and
//! Gateway must withdraw it. Each test asserts what was created, started,
//! removed or kept reserved.
#![cfg(target_os = "linux")]

use assert_cmd::Command;
use aw_gateway::paths::UserContext;
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const RUNTIME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/owner-docker-runtime.py"
);
const ENDPOINT: &str = "unix:///var/run/docker.sock";
const OWNER: &[&str] = &["owner", "sandbox", "--session-id", "abc123"];
const RECONCILE: &[&str] = &["reconcile", "sandbox"];
const REMOVE: &[&str] = &["remove", "sandbox", "--session-id", "abc123"];
const STOP: &[&str] = &["stop", "sandbox", "--session-id", "abc123"];
const HELD: &str = "aw-gateway/sandbox-abc123/held";

struct Fixture(TempDir);

impl Fixture {
    fn new(case: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display();
        let sample = include_str!("../examples/podman/gateway-owner.toml")
            .replace(
                "type = \"podman\"",
                &format!(
                    "type = \"docker\"\ndocker_host = \"{ENDPOINT}\"\nprogram = \"{RUNTIME}\""
                ),
            )
            .replace(".cache/aw-gateway", &format!("{root}/aw-gateway"))
            .replace("/run/user/{uid}/aw-owner", &format!("{root}/ctl"))
            .replace("cleanup = \"always\"", "cleanup = \"never\"");
        fs::write(dir.path().join("gateway.toml"), sample).unwrap();
        let fixture = Self(dir);
        fixture.set_case(case);
        fixture
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.path().join(file)
    }

    fn set_case(&self, case: &str) {
        fs::write(self.path("case"), case).unwrap();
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
            .env("AW_GATEWAY_CONFIG", self.path("gateway.toml"))
            .env("AW_GATEWAY_STATE_HOME", self.path("state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.path("cfg"))
            // The fixture refuses any command that follows the caller's own
            // engine selection instead of the configured socket.
            .env("DOCKER_HOST", "tcp://192.0.2.1:2375")
            .env("DOCKER_CONTEXT", "elsewhere")
            .args(args);
        cmd
    }

    fn change_config(&self, from: &str, to: &str) {
        let config = self.path("gateway.toml");
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains(from), "{from}");
        fs::write(config, text.replace(from, to)).unwrap();
    }

    fn record(&self) -> PathBuf {
        self.path(&fs::read_to_string(self.path("record")).expect("expected docker create"))
    }

    fn read_record(&self) -> Value {
        serde_json::from_slice(&fs::read(self.record()).unwrap()).unwrap()
    }

    /// Recovery records under any engine or target scope.
    fn records(&self) -> usize {
        let Ok(scopes) = fs::read_dir(self.path("state/aw-gateway/reconcile")) else {
            return 0;
        };
        scopes
            .flatten()
            .filter_map(|scope| fs::read_dir(scope.path()).ok())
            .flat_map(|entries| entries.flatten())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .count()
    }

    fn creates(&self) -> usize {
        fs::read_to_string(self.path("creates")).map_or(0, |log| log.lines().count())
    }

    fn removed(&self) -> bool {
        let wanted = format!("rm {}", guest());
        fs::read_to_string(self.path("actions"))
            .is_ok_and(|log| log.lines().any(|line| line == wanted))
    }

    /// Provide another name for the workspace root and an unrelated directory.
    fn link_workspace(&self) {
        fs::create_dir_all(self.path("aw-gateway/other")).unwrap();
        std::os::unix::fs::symlink(self.path("aw-gateway"), self.path("alias")).unwrap();
    }

    /// The fixture records every command outside the expected Docker
    /// contract. Without this check a fixture refusal could pass for the
    /// Gateway refusal under test.
    fn assert_contract_kept(&self, context: &str) {
        let log = fs::read_to_string(self.path("unexpected")).unwrap_or_default();
        assert!(log.is_empty(), "{context}: {log}");
    }
}

fn guest() -> String {
    "a".repeat(64)
}

fn non_root() -> bool {
    let user = UserContext::current().unwrap();
    user.uid != 0 && user.gid != 0
}

/// Leave a running guest whose owner died once the engine accepted the start.
fn interrupted_owner() -> Fixture {
    let dir = Fixture::new("kill-start");
    // Without an agent, stop waits this long before it asks the engine.
    dir.change_config(
        "idle_grace = \"0s\"",
        "idle_grace = \"0s\", shutdown_timeout = \"1s\"",
    );
    let mut owner = dir
        .process(OWNER)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !dir.path("paused").exists() && Instant::now() < until {
        assert!(
            owner.try_wait().unwrap().is_none(),
            "owner exited before start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert!(dir.path("paused").exists(), "owner did not reach start");
    assert!(dir.read_record()["runtime_id"].is_string());
    dir.assert_contract_kept("interrupted owner");
    dir
}

#[test]
fn docker_owner_creates_a_stopped_root_guest_and_starts_only_the_saved_id() {
    if !non_root() {
        return;
    }
    let dir = Fixture::new("stopped");
    dir.command(OWNER).assert().failure();
    dir.assert_contract_kept("first owner");
    assert_eq!(dir.creates(), 1);
    let started: Vec<String> =
        serde_json::from_slice(&fs::read(dir.path("start")).unwrap()).unwrap();
    assert_eq!(started, ["start", guest().as_str()]);
    assert!(dir.removed());
    assert!(!dir.path("container").exists());
    assert!(!dir.record().exists());
    assert_eq!(dir.records(), 0);

    // Confirmed removal frees the workspace for the next owner.
    dir.command(OWNER).assert().failure();
    dir.assert_contract_kept("second owner");
    assert_eq!(dir.creates(), 2);
    assert!(!dir.path("container").exists());
    assert_eq!(dir.records(), 0);
}

#[test]
fn docker_owner_never_starts_a_guest_whose_process_or_lifecycle_settings_differ() {
    if !non_root() {
        return;
    }
    for case in [
        "init",
        "init-unset",
        "host-pid",
        "userns-host",
        "nonroot",
        "restart",
    ] {
        let dir = Fixture::new(case);
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 1, "{case}");
        assert!(!dir.path("start").exists(), "{case}");
        // The workspace stays reserved for as long as the refused guest exists.
        assert!(
            dir.record().exists() || !dir.path("container").exists(),
            "{case}"
        );
        dir.command(RECONCILE).assert().success();
        assert!(!dir.path("start").exists(), "{case}");
        assert!(!dir.path("container").exists(), "{case}");
        assert_eq!(dir.records(), 0, "{case}");
        dir.assert_contract_kept(case);
    }
}

#[test]
fn docker_owner_requires_a_verified_free_mount_from_the_engine_inventory() {
    if !non_root() {
        return;
    }
    // A label, a bind mount without the label, a mount of the enclosing
    // directory, another name for the same directory, a paused or restarting
    // guest, a listed guest that cannot be read and an unreadable inventory.
    for case in [
        "peer-label",
        "peer-bind",
        "peer-parent",
        "peer-child",
        "peer-paused",
        "peer-restarting",
        "peer-unreadable",
        "list-unavailable",
    ] {
        let dir = Fixture::new(case);
        dir.link_workspace();
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 0, "{case}");
        assert_eq!(dir.records(), 0, "{case}");
        dir.assert_contract_kept(case);
    }
    // A stopped guest, one using another directory, one the engine reports
    // as removed after listing it and one without mounts leave it free.
    for case in [
        "peer-exited",
        "peer-elsewhere",
        "peer-vanished",
        "null-lists",
    ] {
        let dir = Fixture::new(case);
        dir.link_workspace();
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 1, "{case}");
        assert!(dir.path("start").exists(), "{case}");
        dir.assert_contract_kept(case);
    }
}

#[test]
fn docker_owner_requires_a_rootful_linux_engine_it_can_identify() {
    if !non_root() {
        return;
    }
    for case in ["rootless", "userns", "windows", "info-unavailable"] {
        let dir = Fixture::new(case);
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 0, "{case}");
        assert_eq!(dir.records(), 0, "{case}");
        assert!(!dir.path("container").exists(), "{case}");
        dir.assert_contract_kept(case);
    }
}

#[test]
fn an_ambiguous_docker_create_holds_the_workspace_until_removal_is_certain() {
    if !non_root() {
        return;
    }
    // Docker can finish a create after its client reports an error or dies.
    for case in ["late-error", "late-killed"] {
        let dir = Fixture::new(case);
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 1, "{case}");
        assert!(dir.read_record()["runtime_id"].is_null(), "{case}");

        // Another target naming the same directory can neither use nor delete it.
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
        dir.command(&["config", "validate"]).assert().success();
        dir.command(&["up", "ordinary", "--session-id", "abc123"])
            .assert()
            .failure();
        let sentinel = dir.path(HELD);
        fs::write(&sentinel, "live").unwrap();
        dir.command(&["remove", "ordinary", "--session-id", "abc123"])
            .assert()
            .failure();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "live", "{case}");
        fs::write(&config, sample).unwrap();

        // An absent guest is not yet proof that nothing will appear.
        dir.command(RECONCILE).assert().failure();
        dir.command(OWNER).assert().failure();
        assert!(dir.record().exists(), "{case}");
        assert_eq!(dir.creates(), 1, "{case}");
        dir.assert_contract_kept(case);

        fs::rename(dir.path("late"), dir.path("container")).unwrap();
        dir.command(RECONCILE).assert().success();
        assert!(dir.removed(), "{case}");
        assert!(!dir.path("start").exists(), "{case}");
        assert!(!dir.path("container").exists(), "{case}");
        assert_eq!(dir.records(), 0, "{case}");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "live", "{case}");

        // Confirmed removal releases the workspace for a new owner.
        dir.set_case("stopped");
        dir.command(OWNER).assert().failure();
        assert_eq!(dir.creates(), 2, "{case}");
        dir.assert_contract_kept(case);
    }
}

#[test]
fn another_engine_on_the_same_socket_cannot_release_a_held_workspace() {
    if !non_root() {
        return;
    }
    let dir = Fixture::new("late-killed");
    dir.command(OWNER).assert().failure();
    let record = dir.record();
    let sentinel = dir.path(HELD);
    fs::write(&sentinel, "live").unwrap();

    // A different daemon now answers on the socket. It has no such guest,
    // which says nothing about the engine that received the create.
    fs::write(dir.path("engine"), "engine-b").unwrap();
    dir.change_config("cleanup = \"never\"", "cleanup = \"always\"");
    for args in [RECONCILE, REMOVE, OWNER] {
        let output = dir.command(args).output().unwrap();
        assert!(args != OWNER || !output.status.success(), "{args:?}");
        assert!(record.exists(), "{args:?}");
        assert_eq!(dir.creates(), 1, "{args:?}");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "live", "{args:?}");
    }
    dir.change_config("cleanup = \"always\"", "cleanup = \"never\"");

    // The original engine returns with the late guest and can settle it.
    fs::remove_file(dir.path("engine")).unwrap();
    fs::rename(dir.path("late"), dir.path("container")).unwrap();
    dir.command(RECONCILE).assert().success();
    assert!(dir.removed());
    assert!(!dir.path("start").exists());
    assert!(!dir.path("container").exists());
    assert_eq!(dir.records(), 0);
    dir.assert_contract_kept("lost create");
}

#[test]
fn an_engine_replaced_between_create_and_start_leaves_the_guest_unstarted_and_reserved() {
    if !non_root() {
        return;
    }
    // The fixture switches daemons as soon as the create has answered.
    let dir = Fixture::new("swap-after-create");
    dir.command(OWNER).assert().failure();
    assert_eq!(dir.creates(), 1);
    assert!(!dir.path("start").exists());
    assert!(dir.path("container").exists());
    assert!(dir.record().exists());

    // Neither rollback nor a later sweep through the new daemon may clear it.
    for args in [RECONCILE, REMOVE, OWNER] {
        let output = dir.command(args).output().unwrap();
        assert!(args != OWNER || !output.status.success(), "{args:?}");
        assert!(dir.path("container").exists(), "{args:?}");
        assert!(dir.record().exists(), "{args:?}");
        assert_eq!(dir.creates(), 1, "{args:?}");
    }

    fs::remove_file(dir.path("engine")).unwrap();
    dir.command(RECONCILE).assert().success();
    assert!(dir.removed());
    assert!(!dir.path("start").exists());
    assert!(!dir.path("container").exists());
    assert_eq!(dir.records(), 0);
    dir.assert_contract_kept("replaced engine");
}

#[test]
fn stopping_an_interrupted_docker_owner_needs_the_same_engine_to_confirm_removal() {
    if !non_root() {
        return;
    }
    // The engine that ran the guest confirms its removal.
    let dir = interrupted_owner();
    dir.set_case("stopped");
    dir.command(STOP).assert().success();
    assert!(dir.removed());
    assert!(!dir.path("container").exists());
    assert_eq!(dir.records(), 0);
    dir.assert_contract_kept("stop");

    // A different daemon answers as soon as the stop has returned. Its
    // empty inventory says nothing about the guest that was stopped.
    let dir = interrupted_owner();
    let control = dir
        .path("ctl")
        .join(dir.read_record()["container"].as_str().unwrap())
        .join("control.token");
    assert!(control.is_file());
    dir.set_case("swap-after-stop");
    dir.command(STOP).assert().failure();
    assert!(
        control.is_file(),
        "old engine still owns the control directory"
    );
    assert!(dir.record().exists());
    assert!(dir.path("container").exists());
    assert!(!dir.removed());

    fs::remove_file(dir.path("engine")).unwrap();
    dir.command(RECONCILE).assert().success();
    assert!(dir.removed());
    assert!(!dir.path("container").exists());
    assert_eq!(dir.records(), 0);
    assert!(!control.exists());
    dir.assert_contract_kept("stop across engines");
}
