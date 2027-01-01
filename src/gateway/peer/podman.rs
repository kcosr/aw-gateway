//! Podman guests for peer sessions. The owner saves a pin before each host
//! effect, so recovery can find it. Only `create` starts a guest. Only
//! `retire` settles one, and it keeps failing while any outcome is uncertain.
use crate::config::{
    ContainerRuntimeType, GatewayConfig, IdleCleanupAction, IdleCleanupOwner, TargetAccessMethod,
    TargetConfig, TargetMode, WorkspaceCleanup,
};
use crate::context::RuntimeContext;
use crate::gateway::{
    Runtime, lifecycle::ContainerReadinessPlan, modal, resources::Selection, session,
    token::random_hex_token,
};
use crate::runtime::{ContainerExecSpec, ContainerInspect, InstanceState, RunRejected};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Child;

#[cfg(test)]
mod tests;

const STOP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// Nothing has touched the host.
    #[default]
    Reserved,
    /// The directory may exist. Podman has no outstanding request.
    Prepared,
    /// A create may still be in flight, even if no guest is visible.
    Creating,
    /// The guest's full ID is known.
    Created,
    /// The guest is confirmed absent. Only the directory can remain.
    Removed,
}

/// Everything needed to find and prove ownership of one deployment.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    stage: Stage,
    engine: String,
    container: String,
    workspace: PathBuf,
    creation: String,
    boot: String,
    directory: Option<(u64, u64)>,
    id: Option<String>,
    start: Option<(i64, String)>,
}

/// A running guest. The locks and marker keep other Gateway processes from
/// treating it as idle. Drop every handle before calling `retire`.
pub(super) struct Guest {
    runtime: Runtime,
    resources: Option<Selection>,
    pin: Pin,
    _session: session::SessionGuard,
    _hold: session::FileLock,
}

/// Check the merged target. Name every field, so that a new setting cannot
/// reach an exported profile without a decision here.
pub(super) fn check(cfg: &GatewayConfig, target: &str) -> Result<()> {
    let TargetConfig {
        image,
        network_enabled,
        preserve_ssh_core_limit,
        resources: _,
        mode,
        name: _,
        ephemeral_name: _,
        access,
        workspace,
        runtime,
        identity: _,
        container_user: _,
        container_home: _,
        container_env: _,
        session_env: _,
        session_env_inherit,
        container_mounts,
        host_socket_exposures,
        stop_when_idle,
        remove_on_stop,
        idle_cleanup,
        local_ssh,
        container_ssh: _,
        control_sockets: _,
        container_bootstrap,
        lifecycle_steps,
        host_steps,
        container_bootstrap_steps,
        container_agent,
        owner_profiles,
        owner_pty_slots,
    } = cfg.effective_target(target)?;
    ensure!(
        owner_profiles.is_none() && owner_pty_slots.is_none(),
        "owner targets cannot be exported as build profiles"
    );
    let pinned = image
        .rsplit_once("@sha256:")
        .is_some_and(|(_, digest)| digest.len() == 64 && lower_hex(digest));
    let args = &runtime.extra_run_args;
    for (met, rule) in [
        (
            cfg.runtime.runtime_type == ContainerRuntimeType::Podman,
            "runtime.type = \"podman\"",
        ),
        (pinned, "an image pinned by sha256 digest"),
        (network_enabled == Some(false), "network_enabled = false"),
        (mode == TargetMode::Ephemeral, "mode = \"ephemeral\""),
        (
            access.method == TargetAccessMethod::RuntimeExec && local_ssh.is_none(),
            "access.method = \"runtime_exec\" without local_ssh",
        ),
        (
            workspace.cleanup == WorkspaceCleanup::Always,
            "workspace.cleanup = \"always\"",
        ),
        (
            stop_when_idle
                && remove_on_stop
                && idle_cleanup.is_some_and(|policy| {
                    policy.owner == IdleCleanupOwner::Gateway
                        && policy.action == IdleCleanupAction::ExitContainer
                        && policy.preserve_processes.is_empty()
                }),
            "stop_when_idle, remove_on_stop and idle_cleanup by gateway with exit_container",
        ),
        (session_env_inherit.is_empty(), "no session_env_inherit"),
        (
            container_mounts.is_empty() && host_socket_exposures.is_empty(),
            "no extra mounts or host sockets",
        ),
        (
            lifecycle_steps.is_empty()
                && host_steps.is_empty()
                && container_bootstrap_steps.is_empty(),
            "no lifecycle, host or bootstrap steps",
        ),
        (
            !container_agent.enabled && !container_bootstrap.enabled && !preserve_ssh_core_limit,
            "no container agent or bootstrap",
        ),
        (
            args.iter().any(|arg| arg == "--pull=never") && args.iter().all(|arg| safe_arg(arg)),
            "runtime.extra_run_args with --pull=never and only --read-only, \
             --security-opt=no-new-privileges, --cap-drop=all or --pids-limit=N",
        ),
    ] {
        ensure!(met, "peer target {target:?} requires {rule}");
    }
    Ok(())
}

fn safe_arg(arg: &str) -> bool {
    matches!(
        arg,
        "--pull=never" | "--read-only" | "--security-opt=no-new-privileges" | "--cap-drop=all"
    ) || arg
        .strip_prefix("--pids-limit=")
        .is_some_and(|limit| limit.parse::<u32>().is_ok_and(|n| n > 0))
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn open(cfg: &GatewayConfig, target: &str, instance: &str) -> Result<Runtime> {
    ensure!(
        instance.len() == 32 && lower_hex(instance),
        "invalid peer instance"
    );
    let mut runtime = Runtime::from_config(
        cfg.clone(),
        Some(target),
        Some(instance.to_owned()),
        false,
        None,
        RuntimeContext::empty(),
    )
    .await?;
    ensure!(
        runtime.identity.target_name == target
            && runtime.identity.container_name.contains(instance),
        "peer target name must include {{session_id}}"
    );
    runtime
        .container_runtime
        .validate_recovery_endpoint()
        .await?;
    Ok(runtime)
}

/// Identify the local Podman store. A missing guest proves nothing if the
/// configuration now selects a different one.
fn engine(runtime: &Runtime) -> Result<String> {
    let engine = &runtime.container_runtime;
    let selection = serde_json::to_vec(&(engine.recovery_endpoint()?, engine.env()))?;
    Ok(format!("{:x}", Sha256::digest(selection)))
}

fn boot_id() -> Result<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").context("read boot ID")
}

fn directory(path: &Path) -> Result<Option<(u64, u64)>> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_dir(), "peer workspace is not a directory");
            Ok(Some((meta.dev(), meta.ino())))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("inspect peer workspace"),
    }
}

/// The PID alone could be reused. Pair it with the kernel's start time.
fn start_identity(inspect: &ContainerInspect) -> Result<(i64, String)> {
    let pid = inspect
        .state
        .pid
        .filter(|pid| *pid > 0)
        .context("missing guest PID")?;
    Ok((pid, session::process_start_time(pid.try_into()?)?))
}

impl Pin {
    fn verify(&self, runtime: &Runtime, inspect: &ContainerInspect) -> Result<()> {
        ensure!(
            inspect.id.len() == 64
                && lower_hex(&inspect.id)
                && self.id.as_ref().is_none_or(|id| *id == inspect.id)
                && inspect.name == self.container
                && !self.creation.is_empty()
                && runtime.creation_id(inspect) == Some(&self.creation),
            "peer guest was replaced"
        );
        Ok(())
    }

    fn verify_ready(
        &self,
        runtime: &Runtime,
        resources: Option<&Selection>,
        inspect: &ContainerInspect,
        state: InstanceState,
    ) -> Result<()> {
        ensure!(state == InstanceState::Running, "peer guest is not running");
        self.verify(runtime, inspect)?;
        runtime.validate_labels(inspect)?;
        runtime.validate_recovery_scope(inspect)?;
        runtime.verify_network(inspect)?;
        if let Some(resources) = resources {
            resources.verify(inspect)?;
        }
        Ok(())
    }
}

pub(super) async fn create(
    cfg: &GatewayConfig,
    target: &str,
    instance: &str,
    mut save: impl FnMut(&Pin) -> Result<()> + Send,
) -> Result<Guest> {
    check(cfg, target)?;
    let runtime = open(cfg, target, instance).await?;
    let user = &runtime.identity.user;
    ensure!(
        user.uid != 0 && runtime.identity.session_uid != 0,
        "peer target requires rootless Podman and a non-root session user"
    );
    let workspace = &runtime.paths.workspace;
    let engine_client = &runtime.container_runtime;
    let _lock = runtime.acquire_lifecycle_lock().await?;
    let admission = runtime.admit_container().await?;
    let (plan, resources) = runtime.readiness_after_preparation(admission).await?;
    ensure!(
        matches!(plan, ContainerReadinessPlan::CreateMissing) && directory(workspace)?.is_none(),
        "peer guest or workspace already exists"
    );

    let mut pin = Pin {
        stage: Stage::Prepared,
        engine: engine(&runtime)?,
        container: runtime.identity.container_name.clone(),
        workspace: workspace.clone(),
        creation: random_hex_token()?,
        boot: boot_id()?,
        ..Pin::default()
    };
    save(&pin)?;
    let parent = workspace.parent().context("workspace needs a parent")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700).recursive(true).create(parent)?;
    // Fail on any existing entry, so the directory is provably ours.
    builder
        .recursive(false)
        .create(workspace)
        .context("create peer workspace")?;
    pin.directory = directory(workspace)?;
    save(&pin)?;
    // The lifecycle lock already created the state directory.
    ensure!(
        !workspace
            .canonicalize()?
            .starts_with(user.state_dir().canonicalize()?),
        "peer workspace must be outside the Gateway state directory"
    );
    if let Some(controller) = &cfg.modal {
        modal::store::check_mount(user, &controller.config_file, workspace)?;
    }

    let hold = runtime.hold_session()?;
    let session = runtime.create_session_marker_async("peer", false).await?;
    let mut inputs = runtime.prepare_container_inputs().await?;
    inputs.resources = resources.clone();
    let mut spec = runtime.container_run_spec_with_inputs(None, None, &inputs, None)?;
    runtime.label_recovery_start(&mut spec, Some(&pin.creation))?;
    // Podman otherwise copies host proxy settings into the guest, and leaves
    // writable volumes behind for images that declare them.
    spec.extra_run_args
        .extend(["--http-proxy=false", "--image-volume=ignore"].map(String::from));

    pin.stage = Stage::Creating;
    if let Err(error) = save(&pin) {
        // Podman was never asked. Do not leave a saved pin that says it was.
        pin.stage = Stage::Prepared;
        let _ = save(&pin);
        return Err(error);
    }
    let id = match engine_client.create_instance(&spec).await {
        Ok(id) => id,
        Err(error) => {
            if error.is::<RunRejected>() {
                pin.stage = Stage::Prepared;
                save(&pin)?;
            }
            return Err(error);
        }
    };
    pin.stage = Stage::Created;
    pin.id = Some(id.clone());
    save(&pin)?;
    // Validate the stopped guest before starting any of its code. The
    // creation process has returned, but the name may no longer be ours.
    let (created, state) = engine_client
        .inspect_instance(&id)
        .await?
        .context("guest disappeared before start")?;
    ensure!(
        state == InstanceState::Created,
        "expected a stopped new guest"
    );
    pin.verify(&runtime, &created)?;
    engine_client.start(&id).await?;
    let (inspect, state) = engine_client
        .inspect_instance(&id)
        .await?
        .context("peer guest is missing after start")?;
    pin.verify_ready(&runtime, resources.as_ref(), &inspect, state)?;
    pin.start = Some(start_identity(&inspect)?);
    save(&pin)?;
    Ok(Guest {
        runtime,
        resources,
        pin,
        _session: session,
        _hold: hold,
    })
}

impl Guest {
    /// Start one command in the original guest, without ever starting the
    /// guest itself. Signal the child's process group to stop its pipes.
    /// Killing the client may leave the command running until `retire`.
    pub(super) async fn spawn(
        &self,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        input: bool,
    ) -> Result<Child> {
        ensure!(
            argv.first().is_some_and(|program| !program.is_empty()),
            "missing guest command"
        );
        let runtime = &self.runtime;
        let id = self.pin.id.as_ref().context("missing guest ID")?;
        // Gateway starts and stops take this lock. Hold it until the client
        // is running, and address the guest by its full ID.
        let _lock = runtime.acquire_lifecycle_lock().await?;
        let (inspect, state) = runtime
            .container_runtime
            .inspect_instance(id)
            .await?
            .context("peer guest is gone")?;
        self.pin
            .verify_ready(runtime, self.resources.as_ref(), &inspect, state)?;
        ensure!(
            self.pin.start == Some(start_identity(&inspect)?),
            "peer guest was restarted"
        );
        runtime
            .container_runtime
            .spawn_exec(&ContainerExecSpec {
                stdin_tty: input,
                stdout_tty: false,
                user: runtime.exec_identity(),
                cwd,
                env: runtime.session_env()?,
                container_name: id.clone(),
                command: argv,
            })
            .await
    }
}

/// Remove the exact guest and directory in `pin`. Safe to repeat with the last
/// saved pin. An error means the slot must stay occupied.
pub(super) async fn retire(
    cfg: &GatewayConfig,
    target: &str,
    instance: &str,
    pin: &Pin,
    mut save: impl FnMut(&Pin) -> Result<()> + Send,
) -> Result<()> {
    let mut pin = pin.clone();
    let runtime = open(cfg, target, instance).await?;
    if pin.stage == Stage::Reserved {
        ensure!(
            runtime
                .container_runtime
                .inspect(&runtime.identity.container_name)
                .await?
                .is_none()
                && directory(&runtime.paths.workspace)?.is_none(),
            "peer resources exist without a saved pin"
        );
        return Ok(());
    }
    ensure!(
        pin.container == runtime.identity.container_name
            && pin.workspace == runtime.paths.workspace
            && pin.engine == engine(&runtime)?,
        "peer target or Podman settings changed. Restore them to finish cleanup"
    );
    let _lock = runtime.acquire_lifecycle_lock().await?;
    remove_guest(&runtime, &mut pin, &mut save).await?;
    remove_workspace(&runtime, &pin).await
}

async fn remove_guest(
    runtime: &Runtime,
    pin: &mut Pin,
    save: &mut (impl FnMut(&Pin) -> Result<()> + Send),
) -> Result<()> {
    let engine = &runtime.container_runtime;
    let reference = pin.id.as_ref().unwrap_or(&pin.container);
    if let Some((inspect, mut state)) = engine.inspect_instance(reference).await? {
        pin.verify(runtime, &inspect)?;
        let id = inspect.id;
        if pin.id.is_none() {
            pin.id = Some(id.clone());
            pin.stage = Stage::Created;
            save(pin)?;
        }
        if state == InstanceState::Running {
            engine.stop_instance(&id, STOP_TIMEOUT).await?;
            let (inspect, stopped) = engine
                .inspect_instance(&id)
                .await?
                .context("peer guest disappeared during stop")?;
            pin.verify(runtime, &inspect)?;
            state = stopped;
        }
        ensure!(
            matches!(state, InstanceState::Created | InstanceState::Exited),
            "peer guest did not settle ({state:?})"
        );
        // Without --force this also refuses a guest that a late start revived.
        engine.rm(&id).await?;
    } else if pin.stage == Stage::Creating {
        // The client can outlive a killed service. Only a reboot proves that
        // no request is left to create this guest later.
        ensure!(
            pin.boot != boot_id()?,
            "peer guest creation may still be in progress"
        );
    }
    if let Some(id) = &pin.id {
        ensure!(engine.inspect(id).await?.is_none(), "peer guest remains");
    }
    ensure!(
        engine.inspect(&pin.container).await?.is_none(),
        "another container uses the peer guest name"
    );
    if pin.stage != Stage::Removed {
        pin.stage = Stage::Removed;
        save(pin)?;
    }
    Ok(())
}

async fn remove_workspace(runtime: &Runtime, pin: &Pin) -> Result<()> {
    let Some(found) = directory(&pin.workspace)? else {
        return Ok(());
    };
    let Some(pinned) = pin.directory else {
        // Interrupted between creating and recording the directory. Nothing
        // was written to it yet, so refuse to remove any contents.
        return std::fs::remove_dir(&pin.workspace).context("remove unrecorded peer workspace");
    };
    ensure!(found == pinned, "peer workspace was replaced");
    // Probe the private locks. The guest could have forged or erased markers.
    drop((runtime.hold_session()?, runtime.hold_workspace()?));
    ensure!(!runtime.sessions_busy()?, "peer session is still in use");
    let Some(_exclusive) = runtime.try_workspace_cleanup_lock(None)? else {
        bail!("peer workspace is still in use");
    };
    runtime.remove_session_workspace().await?;
    ensure!(
        directory(&pin.workspace)?.is_none(),
        "peer workspace remains after removal"
    );
    Ok(())
}
