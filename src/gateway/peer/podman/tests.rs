use super::*;
use crate::test_support::write_executable_fixture;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;

const INSTANCE: &str = "0123456789abcdef0123456789abcdef";
const CHILD: &str = "AW_GATEWAY_PEER_PODMAN_TEST";

/// A single guest kept in files. `create-mode` selects how creation ends.
const PODMAN: &str = r#"#!/bin/sh
s='@STATE@'
echo "$*" >> "$s/calls"
absent() { echo '[]'; echo "Error: no such container $1" >&2; exit 125; }
case "$1 $2" in
"system connection") echo '[]' ;;
"container exists") exit 1 ;;
"container inspect")
    [ -f "$s/id" ] || absent "$4"
    case "$4" in "$(cat "$s/id")" | "$(cat "$s/name")") ;; *) absent "$4" ;; esac
    status=$(cat "$s/status")
    running=false; [ "$status" = running ] && running=true
    echo "[{\"Id\":\"$(cat "$s/id")\",\"Name\":\"$(cat "$s/name")\",\"State\":{\"Running\":$running,\"Status\":\"$status\",\"Pid\":$(cat "$s/pid")},\"HostConfig\":{\"NetworkMode\":\"none\"},\"Config\":{\"Labels\":{$(cat "$s/labels")}}}]"
    ;;
"create "*)
    mode=$(cat "$s/create-mode" 2>/dev/null)
    [ "$mode" = reject ] && exit 125
    [ "$mode" = killed ] && kill -9 $$
    labels= name=
    while [ $# -gt 0 ]; do
        case "$1" in
        --name) name=$2; shift ;;
        --label) labels="$labels,\"${2%%=*}\":\"${2#*=}\""; shift ;;
        esac
        shift
    done
    id=$(printf 'a%.0s' 1 2 3 4 5 6 7 8); id=$id$id$id$id; id=$id$id
    echo "${labels#,}" > "$s/labels"
    echo "$name" > "$s/name"
    echo created > "$s/status"
    echo "$id" > "$s/id"
    [ "$mode" = late ] && { mv "$s/id" "$s/late"; kill -9 $$; }
    echo "$id"
    ;;
"start "*) echo running > "$s/status" ;;
"stop "*) echo exited > "$s/status" ;;
"rm "*) [ "$(cat "$s/status")" = running ] && exit 2; rm "$s/id" ;;
"unshare "*) shift; exec "$@" ;;
"exec "*)
    while [ "$1" != "$(cat "$s/id")" ]; do shift; done
    shift; exec "$@" ;;
*) exit 64 ;;
esac
"#;

struct Lab {
    dir: tempfile::TempDir,
    cfg: GatewayConfig,
    saved: Arc<Mutex<Vec<Pin>>>,
}

fn config(dir: &Path, extra: &str) -> GatewayConfig {
    let path = dir.join("gateway.toml");
    std::fs::write(
        &path,
        format!(
            r#"
schema_version = "1"
default_target = "build"
runtime.type = "podman"
runtime.program = "{dir}/podman"
[targets.build]
image = "localhost/build@sha256:{digest}"
mode = "ephemeral"
ephemeral_name = "peer-{{session_id}}"
container_user = "builder"
container_home = "/work"
stop_when_idle = true
remove_on_stop = true
network_enabled = false
access.method = "runtime_exec"
identity = {{ session_user = "builder", session_uid = "1000", session_gid = "1000", session_home = "/work" }}
workspace = {{ path = "{dir}/aw-gateway/{{session_id}}", container_path = "/work", cleanup = "always" }}
container_agent.enabled = false
idle_cleanup = {{ owner = "gateway", action = "exit_container" }}
runtime.extra_run_args = ["--pull=never", "--read-only", "--pids-limit=512"]
{extra}
"#,
            dir = dir.display(),
            digest = "0".repeat(64),
        ),
    )
    .unwrap();
    GatewayConfig::load(&path).unwrap()
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = PODMAN.replace("@STATE@", dir.path().to_str().unwrap());
        write_executable_fixture(&dir.path().join("podman"), script);
        std::fs::write(dir.path().join("pid"), std::process::id().to_string()).unwrap();
        let cfg = config(dir.path(), "");
        Self {
            dir,
            cfg,
            saved: Arc::default(),
        }
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.dir.path().join("create-mode"), mode).unwrap();
    }

    fn save(&self) -> impl FnMut(&Pin) -> Result<()> + Send + use<> {
        let saved = Arc::clone(&self.saved);
        move |pin| {
            // Exercise the persistent form, as a restarted owner would.
            let raw = serde_json::to_vec(pin)?;
            saved.lock().unwrap().push(serde_json::from_slice(&raw)?);
            Ok(())
        }
    }

    fn pin(&self) -> Pin {
        self.saved.lock().unwrap().last().unwrap().clone()
    }

    fn stages(&self) -> Vec<Stage> {
        self.saved.lock().unwrap().iter().map(|p| p.stage).collect()
    }

    async fn create(&self) -> Result<Guest> {
        create(&self.cfg, "build", INSTANCE, self.save()).await
    }

    async fn retire(&self, pin: &Pin) -> Result<()> {
        retire(&self.cfg, "build", INSTANCE, pin, self.save()).await
    }

    fn workspace(&self) -> PathBuf {
        self.dir.path().join("aw-gateway").join(INSTANCE)
    }

    fn guest_exists(&self) -> bool {
        self.dir.path().join("id").exists()
    }

    fn calls(&self, verb: &str) -> usize {
        let calls = std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default();
        calls.lines().filter(|line| line.starts_with(verb)).count()
    }
}

/// Lifecycle locks live in the state directory. Keep them out of the user's.
fn isolated(name: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let state = tempfile::tempdir().unwrap();
    assert_cmd::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("gateway::peer::podman::tests::{name}"),
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("AW_GATEWAY_STATE_HOME", state.path())
        .timeout(Duration::from_secs(60))
        .assert()
        .success()
        .stdout(predicates::str::contains("1 passed"));
    false
}

#[tokio::test]
async fn a_guest_runs_commands_until_it_is_retired() {
    if !isolated("a_guest_runs_commands_until_it_is_retired") {
        return;
    }
    fn shared<T: Send + Sync>(_: &T) {}
    let lab = Lab::new();
    let guest = lab.create().await.unwrap();
    shared(&guest);
    assert_eq!(
        lab.stages(),
        [
            Stage::Prepared,
            Stage::Prepared,
            Stage::Creating,
            Stage::Created,
            Stage::Created
        ]
    );
    assert!(guest.runtime.sessions_busy().unwrap());
    let script = "cat; echo err >&2; exit 3".to_owned();
    let mut child = guest
        .spawn(vec!["sh".into(), "-c".into(), script], None, true)
        .await
        .unwrap();
    drop(child.stdin.take());
    let mut stderr = String::new();
    let mut pipe = child.stderr.take().unwrap();
    pipe.read_to_string(&mut stderr).await.unwrap();
    assert_eq!(stderr, "err\n");
    assert_eq!(child.wait().await.unwrap().code(), Some(3));

    drop(guest);
    lab.retire(&lab.pin()).await.unwrap();
    assert!(!lab.guest_exists() && !lab.workspace().exists());
    // The owner may not have recorded the first success.
    lab.retire(&lab.pin()).await.unwrap();
    assert_eq!(lab.calls("rm "), 1);
}

#[tokio::test]
async fn attach_refuses_a_restarted_or_stopped_guest() {
    if !isolated("attach_refuses_a_restarted_or_stopped_guest") {
        return;
    }
    let lab = Lab::new();
    let guest = lab.create().await.unwrap();
    let attach = || guest.spawn(vec!["true".into()], None, false);
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    std::fs::write(lab.dir.path().join("pid"), other.id().to_string()).unwrap();
    assert!(
        attach()
            .await
            .unwrap_err()
            .to_string()
            .contains("restarted")
    );
    other.kill().unwrap();
    other.wait().unwrap();
    std::fs::write(lab.dir.path().join("status"), "exited").unwrap();
    assert!(
        attach()
            .await
            .unwrap_err()
            .to_string()
            .contains("not running")
    );
    assert_eq!(lab.calls("start "), 1);
    assert_eq!(lab.calls("exec "), 0);
}

#[tokio::test]
async fn an_unsettled_create_blocks_until_its_guest_appears() {
    if !isolated("an_unsettled_create_blocks_until_its_guest_appears") {
        return;
    }
    let lab = Lab::new();
    lab.mode("late");
    assert!(lab.create().await.is_err());
    let pin = lab.pin();
    assert_eq!(pin.stage, Stage::Creating);
    for _ in 0..2 {
        let error = lab.retire(&pin).await.unwrap_err();
        assert!(error.to_string().contains("in progress"), "{error}");
        assert!(lab.workspace().exists());
    }
    std::fs::rename(lab.dir.path().join("late"), lab.dir.path().join("id")).unwrap();
    lab.retire(&pin).await.unwrap();
    assert!(!lab.guest_exists() && !lab.workspace().exists());
    // Crash after removal. The saved stage settles the missing guest.
    assert_eq!(lab.pin().stage, Stage::Removed);
    lab.retire(&lab.pin()).await.unwrap();
}

#[tokio::test]
async fn a_reboot_settles_a_create_that_never_finished() {
    if !isolated("a_reboot_settles_a_create_that_never_finished") {
        return;
    }
    let lab = Lab::new();
    lab.mode("killed");
    assert!(lab.create().await.is_err());
    let mut pin = lab.pin();
    assert!(lab.retire(&pin).await.is_err());
    pin.boot = "earlier".into();
    lab.retire(&pin).await.unwrap();
    assert!(!lab.workspace().exists());
}

#[tokio::test]
async fn a_refused_create_or_save_never_blocks_cleanup() {
    if !isolated("a_refused_create_or_save_never_blocks_cleanup") {
        return;
    }
    let lab = Lab::new();
    lab.mode("reject");
    assert!(lab.create().await.is_err());
    lab.retire(&lab.pin()).await.unwrap();
    assert!(!lab.workspace().exists());

    // The owner saves the pin, then refuses because startup was cancelled.
    for stop_at in 1..=3 {
        let lab = Lab::new();
        let mut save = lab.save();
        let mut saves = 0;
        let result = create(&lab.cfg, "build", INSTANCE, |pin| {
            save(pin)?;
            saves += 1;
            ensure!(saves < stop_at, "startup cancelled");
            Ok(())
        })
        .await;
        assert!(result.is_err());
        assert_eq!(lab.calls("create "), 0);
        lab.retire(&lab.pin()).await.unwrap();
        assert!(!lab.workspace().exists());
    }
}

#[tokio::test]
async fn cleanup_never_touches_a_replacement() {
    if !isolated("cleanup_never_touches_a_replacement") {
        return;
    }
    let lab = Lab::new();
    drop(lab.create().await.unwrap());
    let pin = lab.pin();
    let id = lab.dir.path().join("id");
    std::fs::write(&id, "b".repeat(64)).unwrap();
    assert!(lab.retire(&pin).await.is_err());
    assert!(lab.guest_exists() && lab.workspace().exists());

    std::fs::write(&id, "a".repeat(64)).unwrap();
    let original = lab.dir.path().join("original");
    std::fs::rename(lab.workspace(), &original).unwrap();
    std::fs::create_dir(lab.workspace()).unwrap();
    let error = lab.retire(&pin).await.unwrap_err();
    assert!(error.to_string().contains("replaced"), "{error}");
    assert!(!lab.guest_exists() && lab.workspace().exists());

    std::fs::remove_dir(lab.workspace()).unwrap();
    std::fs::rename(&original, lab.workspace()).unwrap();
    lab.retire(&lab.pin()).await.unwrap();
}

#[tokio::test]
async fn a_live_handle_keeps_the_workspace() {
    if !isolated("a_live_handle_keeps_the_workspace") {
        return;
    }
    let lab = Lab::new();
    let guest = lab.create().await.unwrap();
    assert!(lab.retire(&lab.pin()).await.is_err());
    assert!(lab.workspace().exists());
    drop(guest);
    lab.retire(&lab.pin()).await.unwrap();
}

#[test]
fn exported_targets_cannot_inherit_wider_access() {
    let dir = tempfile::tempdir().unwrap();
    check(&config(dir.path(), ""), "build").unwrap();
    for extra in [
        "session_env_inherit = [\"SECRET\"]",
        "container_mounts = [{ source = \"/srv\", target = \"/srv\" }]",
        "lifecycle_steps = [{ phase = \"pre_start\", name = \"host\", command = [\"true\"] }]",
        "[target_defaults]\nsession_env_inherit = [\"SECRET\"]",
        "[[target_defaults.host_steps]]\nname = \"host\"\ncommand = [\"true\"]",
    ] {
        assert!(
            check(&config(dir.path(), extra), "build").is_err(),
            "{extra}"
        );
    }
    for arg in [
        "--privileged",
        "--volume=/:/host",
        "-v",
        "--pids-limit=-1",
        "--pids-limit=0",
        "--security-opt=label=disable",
    ] {
        assert!(!safe_arg(arg), "{arg}");
    }
}
