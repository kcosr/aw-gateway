use super::model::{
    AllStatusEntry, GatewayStatus, InventoryStatus, LaunchDetail, LaunchSummary, ReadyStatus,
    StatusInventory, TargetEntry,
};
use super::{
    OperationRunner, Runtime, client, launch_detail, launch_summaries, modal, resolve_launch_vars,
    status_all_entries, target_entries, validate_launch_passthrough_args,
};
use crate::cli::{
    ClientConfigArgs, LaunchShowArgs, LaunchesArgs, RemoveArgs, RunArgs, SetDefaultArgs, StatusArg,
    StopArgs, TargetsArgs,
};
use crate::config::{
    ContainerRuntimeType, DEFAULT_EPHEMERAL_NAME_PATTERN, GatewayConfig, LaunchConfig,
    LocalSshMode, TargetMode,
};
use crate::context::{RuntimeContext, validate_runtime_context};
use crate::paths::{self, UserContext};
use crate::runtime::{AppleContainerNameCandidates, ContainerRuntime};
use crate::template::{self, Vars};
use anyhow::Context;
use client::ClientConfigOrigin;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub(super) mod builder;
mod ssh;
mod types;

pub(super) use ssh::SshGatewayOperation;
#[cfg(test)]
use ssh::SshRenderOptions;
pub(super) use types::resolve_target_vars;
pub(super) use types::{
    CanonicalLaunchVarValue, CapturedStream, ExecutionOutcome, LaunchPassthroughArgs,
    OperationError, OperationExecutionOptions, OperationMode, OperationResult, OutputSelection,
    RemoveResult, StopResult, SuppliedLaunchVars, SuppliedTargetVars,
};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum GatewayOperation {
    Targets,
    Status {
        target: Option<String>,
        session_id: Option<String>,
    },
    StatusAll,
    Up {
        target: Option<String>,
        session_id: Option<String>,
        vars: SuppliedTargetVars,
    },
    Run {
        target: Option<String>,
        session_id: Option<String>,
        cwd: Option<String>,
        command: Vec<String>,
        options: OperationExecutionOptions,
    },
    Launches,
    LaunchShow {
        name: String,
    },
    Launch {
        name: String,
        session_id: Option<String>,
        vars: SuppliedLaunchVars,
        args: LaunchPassthroughArgs,
        options: OperationExecutionOptions,
    },
    Stop {
        target: Option<String>,
        session_id: Option<String>,
    },
    Remove {
        target: Option<String>,
        session_id: Option<String>,
    },
    SetDefault {
        target_or_image: String,
    },
    ShowDefault,
    ResetDefault,
    ClientConfig {
        target: Option<String>,
        identity_file: Option<PathBuf>,
        origin: ClientConfigOrigin,
    },
}

#[derive(Debug)]
pub(super) enum GatewayOperationResult {
    Targets(Vec<TargetEntry>),
    Status(GatewayStatus),
    StatusAll(StatusInventory),
    Modal {
        outcome: modal::Outcome,
        stream: bool,
    },
    ListenerClosed,
    Up(ReadyStatus),
    Run(ExecutionOutcome),
    Launches(Vec<LaunchSummary>),
    LaunchShow(LaunchDetail),
    Launch(ExecutionOutcome),
    Stop(StopResult),
    Remove(RemoveResult),
    DefaultSelection(String),
    ClientConfig {
        rendered: String,
        written_path: Option<PathBuf>,
    },
}

/// Trusted ingress selected by the caller of the operation layer. Stream mode
/// alone cannot distinguish a local process from an SSH forced command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    LocalCli,
    Ssh,
    #[cfg(any(not(feature = "peer"), test))]
    Http,
}

impl Origin {
    pub(super) fn check_target(
        self,
        cfg: &GatewayConfig,
        target: Option<&str>,
    ) -> OperationResult<()> {
        // The peer client is an explicit CLI path, never a local runtime
        // target or a way to forward an incoming SSH request.
        #[cfg(feature = "peer")]
        if target.is_some_and(|name| cfg.targets.peers.contains_key(name)) {
            return Err(OperationError::disabled_action("expected a local target"));
        }
        if self != Self::LocalCli
            && target.is_some_and(|name| cfg.modal_targets().contains_key(name))
        {
            return Err(OperationError::disabled_action(
                "target unavailable on this interface",
            ));
        }
        Ok(())
    }

    fn filter_launch(self, cfg: &GatewayConfig, name: &mut Option<String>) {
        // Old container labels and live session markers may outlast a launch
        // binding. Hide launch names that have since become private.
        if self != Self::LocalCli
            && name
                .as_deref()
                .is_some_and(|name| super::is_modal_launch(cfg, name))
        {
            *name = None;
        }
    }
}

pub(super) fn lookup_launch(
    cfg: &GatewayConfig,
    name: &str,
    origin: Origin,
) -> OperationResult<LaunchConfig> {
    let unknown = || OperationError::unknown_launch(format!("unknown launch {name:?}"));
    if !cfg.launches.contains_key(name) {
        return Err(unknown());
    }
    let launch = cfg.effective_launch(name)?;
    // A hidden launch must not disclose its variables via validation errors.
    origin
        .check_target(cfg, Some(&launch.target))
        .map_err(|_| unknown())?;
    Ok(launch)
}

impl GatewayOperation {
    pub(super) fn from_targets_args(_args: TargetsArgs) -> Self {
        Self::Targets
    }

    pub(super) fn from_status_args(args: StatusArg) -> Self {
        if args.all {
            Self::StatusAll
        } else {
            Self::Status {
                target: args.target,
                session_id: args.session_id,
            }
        }
    }

    pub(super) fn from_run_args(args: RunArgs) -> OperationResult<Self> {
        if args.command.is_empty() {
            return Err(OperationError::invalid_request(
                "run requires -- followed by a command; use up to start or hold a target",
            ));
        }
        Ok(Self::Run {
            target: args.target,
            session_id: args.session_id,
            cwd: args.cwd,
            command: args.command,
            options: OperationExecutionOptions::STREAM,
        })
    }

    pub(super) fn from_launches_args(_args: LaunchesArgs) -> Self {
        Self::Launches
    }

    pub(super) fn from_launch_show_args(args: LaunchShowArgs) -> Self {
        Self::LaunchShow { name: args.name }
    }

    pub(super) fn launch_run(
        name: String,
        session_id: Option<String>,
        vars: SuppliedLaunchVars,
        args: LaunchPassthroughArgs,
    ) -> Self {
        Self::Launch {
            name,
            session_id,
            vars,
            args,
            options: OperationExecutionOptions::STREAM,
        }
    }

    pub(super) fn from_stop_args(args: StopArgs) -> Self {
        Self::Stop {
            target: args.target,
            session_id: args.session_id,
        }
    }

    pub(super) fn from_remove_args(args: RemoveArgs) -> Self {
        Self::Remove {
            target: args.target,
            session_id: args.session_id,
        }
    }

    pub(super) fn from_set_default_args(args: SetDefaultArgs) -> OperationResult<Self> {
        if args.reset {
            return Ok(Self::ResetDefault);
        }
        let target_or_image = args.target_or_image.ok_or_else(|| {
            OperationError::invalid_request("target or image is required unless --reset is used")
        })?;
        Ok(Self::SetDefault { target_or_image })
    }

    pub(super) fn from_client_config_args(args: ClientConfigArgs) -> Self {
        Self::ClientConfig {
            target: args.target,
            identity_file: args.identity_file,
            origin: ClientConfigOrigin::LocalCli,
        }
    }
}

/// Resolve, authorize and execute against a single immutable configuration.
/// Modal can only enter via an exact target or an explicitly bound launch.
/// The container resolver handles defaults and image aliases separately.
pub(super) async fn execute_operation(
    cfg: GatewayConfig,
    origin: Origin,
    operation: GatewayOperation,
    context: RuntimeContext,
    cancel: Option<CancellationToken>,
) -> OperationResult<GatewayOperationResult> {
    use GatewayOperation as Op;
    use GatewayOperationResult as Reply;
    let selected = match &operation {
        Op::Status { target, .. }
        | Op::Up { target, .. }
        | Op::Run { target, .. }
        | Op::Stop { target, .. }
        | Op::Remove { target, .. } => target.as_deref(),
        _ => None,
    };
    origin.check_target(&cfg, selected)?;
    let builder = selected.and_then(|name| cfg.modal_targets().get(name));
    // Never send creation input through container defaults or image aliases.
    // Reject it even if a nonlocal caller bypassed its strict request parser.
    if let Op::Up { vars, .. } = &operation
        && let Some(key) = vars.first_name()
    {
        if origin != Origin::LocalCli {
            return Err(OperationError::disabled_action(
                "target variables are available only on local up",
            ));
        }
        if builder.is_none() {
            let Some(name) = selected.filter(|name| cfg.targets.containers.contains_key(*name))
            else {
                return Err(OperationError::invalid_request(format!(
                    "target variable {key:?} on up requires an exact configured target. See aw-gateway targets --json"
                )));
            };
            let policy = cfg.effective_target(name)?.resources;
            for (key, value) in vars.values() {
                let choices = policy
                    .as_ref()
                    .and_then(|p| p.vars.get(key))
                    .and_then(|declaration| declaration.values.as_ref());
                if choices.is_none_or(|list| !list.contains(value)) {
                    return Err(OperationError::invalid_request(format!(
                        "unknown target variable or invalid choice for {key:?}. Check targets --json for current choices and status --json for an existing container"
                    )));
                }
            }
        }
    }
    if let Some(builder) = builder {
        return builder::target(&cfg, &context, &builder.workdir, operation).await;
    }
    match operation {
        Op::Targets => Ok(Reply::Targets(target_entries(&cfg, &context, origin)?)),
        Op::Status { target, session_id } => {
            let mut runtime =
                Runtime::from_config(cfg, target.as_deref(), session_id, false, None, context)
                    .await?;
            if origin == Origin::LocalCli {
                runtime.local_resource_vars = Some(Default::default());
            }
            let mut status = runtime.status().await?;
            origin.filter_launch(&runtime.cfg, &mut status.launch);
            for session in &mut status.sessions {
                origin.filter_launch(&runtime.cfg, &mut session.launch);
            }
            Ok(Reply::Status(status))
        }
        Op::StatusAll => Ok(Reply::StatusAll(
            operation_status_all(&cfg, origin, &context).await?,
        )),
        Op::Up {
            target,
            session_id,
            vars,
        } => {
            let mut runtime =
                Runtime::from_config(cfg, target.as_deref(), session_id, true, None, context)
                    .await?;
            if origin == Origin::LocalCli {
                runtime.local_resource_vars = Some(vars.into_values());
            }
            if runtime
                .target
                .local_ssh
                .as_ref()
                .is_some_and(|ssh| ssh.mode == LocalSshMode::Listen)
            {
                if origin != Origin::LocalCli {
                    return Err(OperationError::operation_failed(anyhow::anyhow!(
                        r#"gateway action "up" over SSH is not supported for local_ssh.mode = "listen" targets; use connect or run aw-gateway up locally"#
                    )));
                }
                super::serve_local_listener(runtime).await?;
                return Ok(Reply::ListenerClosed);
            }
            // Warm-up does not acquire an active session marker.
            Ok(Reply::Up(runtime.ensure_ready().await?))
        }
        Op::Run {
            target,
            session_id,
            cwd,
            command,
            options,
        } => {
            let runtime =
                Runtime::from_config(cfg, target.as_deref(), session_id, true, None, context)
                    .await?;
            runtime.require_ordinary_target()?;
            let runner = OperationRunner::run_command(runtime, options, cwd, command);
            Ok(Reply::Run(execute_runner(runner, cancel).await?))
        }
        Op::Launches => Ok(Reply::Launches(launch_summaries(&cfg, origin)?)),
        Op::LaunchShow { name } => {
            let launch = lookup_launch(&cfg, &name, origin)?;
            Ok(Reply::LaunchShow(launch_detail(
                &cfg, &name, &launch, &context,
            )?))
        }
        Op::Launch {
            name,
            session_id,
            vars,
            args,
            options,
        } => {
            let launch = lookup_launch(&cfg, &name, origin)?;
            let resolved_vars = resolve_launch_vars(&name, &launch, &vars)?;
            validate_launch_passthrough_args(&name, &launch, &args)?;
            if let Some(builder) = cfg.modal_targets().get(&launch.target) {
                let action = builder::launch(
                    &builder.workdir,
                    name,
                    &launch,
                    resolved_vars,
                    &args,
                    options,
                )?;
                return builder::execute(&cfg, &context, &launch.target, session_id, action).await;
            }
            let runtime = Runtime::from_config(
                cfg,
                Some(&launch.target),
                session_id,
                true,
                Some(name),
                context,
            )
            .await?;
            let runner = OperationRunner::launch(runtime, options, launch, resolved_vars, args);
            Ok(Reply::Launch(execute_runner(runner, cancel).await?))
        }
        Op::Stop { target, session_id } => Ok(Reply::Stop(
            operation_stop(cfg, target, session_id, context).await?,
        )),
        Op::Remove { target, session_id } => Ok(Reply::Remove(
            operation_remove(cfg, target, session_id, context).await?,
        )),
        Op::SetDefault { target_or_image } => Ok(Reply::DefaultSelection(operation_set_default(
            &cfg,
            target_or_image,
        )?)),
        Op::ShowDefault => Ok(Reply::DefaultSelection(operation_show_default(&cfg)?)),
        Op::ResetDefault => Ok(Reply::DefaultSelection(operation_reset_default(&cfg)?)),
        Op::ClientConfig {
            target,
            identity_file,
            origin,
        } => {
            let (rendered, written_path) =
                operation_client_config(cfg, target, identity_file, origin).await?;
            Ok(Reply::ClientConfig {
                rendered,
                written_path: Some(written_path),
            })
        }
    }
}

async fn execute_runner(
    runner: OperationRunner,
    cancel: Option<CancellationToken>,
) -> anyhow::Result<ExecutionOutcome> {
    match cancel {
        Some(cancel) => runner.run_cancelable(cancel).await,
        None => runner.run().await,
    }
}

fn operation_set_default(cfg: &GatewayConfig, target_or_image: String) -> anyhow::Result<String> {
    let user = UserContext::current()?;
    let _ = client::resolve_target_selection(cfg, Some(&target_or_image))
        .with_context(|| format!("validate default selection {target_or_image:?}"))?;
    paths::ensure_private_dir(&user.config_dir())?;
    let path = user.config_dir().join("default-target");
    std::fs::write(&path, format!("{target_or_image}\n"))?;
    Ok(target_or_image)
}

fn operation_show_default(cfg: &GatewayConfig) -> anyhow::Result<String> {
    if cfg.targets.containers.is_empty() {
        return Ok(client::configured_default_display(cfg));
    }
    let user = UserContext::current()?;
    let Some(selection) = client::read_default_selection(&user).transpose()? else {
        return Ok(client::configured_default_display(cfg));
    };
    client::resolve_target_selection(cfg, Some(&selection))
        .context("validate saved default target")?;
    Ok(selection)
}

fn operation_reset_default(cfg: &GatewayConfig) -> anyhow::Result<String> {
    let user = UserContext::current()?;
    let path = user.config_dir().join("default-target");
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("remove {}", path.display())),
    }
    Ok(client::configured_default_display(cfg))
}

async fn operation_client_config(
    cfg: GatewayConfig,
    target: Option<String>,
    identity_file: Option<PathBuf>,
    origin: ClientConfigOrigin,
) -> OperationResult<(String, PathBuf)> {
    let runtime = client::client_runtime(cfg, target.as_deref()).await?;
    let config = runtime
        .render_client_config(identity_file.as_deref(), origin)
        .await?;
    let written_path = runtime.write_inner_config(&config)?;
    Ok((config, written_path))
}

async fn operation_stop(
    cfg: GatewayConfig,
    target: Option<String>,
    session_id: Option<String>,
    context: RuntimeContext,
) -> OperationResult<StopResult> {
    let runtime =
        Runtime::from_config(cfg, target.as_deref(), session_id, false, None, context).await?;
    let _lock = runtime.acquire_lifecycle_lock().await?;
    let Some(inspect) = runtime
        .container_runtime
        .inspect(&runtime.identity.container_name)
        .await?
    else {
        return Ok(StopResult {
            container: runtime.identity.container_name,
            stopped: false,
        });
    };
    runtime.validate_stable_labels(&inspect)?;
    if runtime.docker_owner_engine.is_some() {
        runtime.validate_recovery_scope(&inspect)?;
        runtime.check_owner_engine().await?;
    }
    runtime.stop_inspected_container(&inspect).await?;
    runtime.note_explicit_stop(&inspect).await?;
    Ok(StopResult {
        container: runtime.identity.container_name,
        stopped: true,
    })
}

async fn operation_remove(
    cfg: GatewayConfig,
    target: Option<String>,
    session_id: Option<String>,
    context: RuntimeContext,
) -> OperationResult<RemoveResult> {
    let runtime =
        Runtime::from_config(cfg, target.as_deref(), session_id, false, None, context).await?;
    let _lock = runtime.acquire_lifecycle_lock().await?;
    let Some(inspect) = runtime
        .container_runtime
        .inspect(&runtime.identity.container_name)
        .await?
    else {
        runtime.retire_absent_recovery().await?;
        runtime.cleanup_published_ssh_port_state();
        runtime.cleanup_control_socket_dir();
        if runtime.should_cleanup_absent_container_workspace() {
            runtime.apply_explicit_remove_workspace_cleanup().await?;
        }
        return Ok(RemoveResult {
            container: runtime.identity.container_name,
            removed: false,
        });
    };
    runtime.validate_stable_labels(&inspect)?;
    if runtime.docker_owner_engine.is_some() {
        runtime.validate_recovery_scope(&inspect)?;
        runtime.check_owner_engine().await?;
    }
    let was_running = inspect.state.running;
    if inspect.state.running {
        runtime.stop_inspected_container(&inspect).await?;
    }
    if let Some(current) = runtime.container_runtime.inspect(&inspect.id).await? {
        if current.id != inspect.id {
            return Err(OperationError::operation_failed(anyhow::anyhow!(
                "container changed during remove"
            )));
        }
        runtime.validate_stable_labels(&current)?;
        runtime.container_runtime.rm(&inspect.id).await?;
    }
    if let Some(current) = runtime
        .container_runtime
        .inspect(&runtime.identity.container_name)
        .await?
    {
        let message = if current.id == inspect.id {
            "runtime did not confirm container removal"
        } else {
            "container changed during remove"
        };
        return Err(OperationError::operation_failed(anyhow::anyhow!(message)));
    }
    runtime.check_owner_engine().await?;
    if !was_running {
        runtime.cleanup_control_socket_dir();
    }
    runtime.cleanup_published_ssh_port_state();
    if let Some(id) = runtime.creation_id(&inspect) {
        runtime.discard_recovery(id);
    }
    runtime.apply_explicit_remove_workspace_cleanup().await?;
    Ok(RemoveResult {
        container: runtime.identity.container_name,
        removed: true,
    })
}

async fn operation_status_all(
    cfg: &GatewayConfig,
    origin: Origin,
    context: &RuntimeContext,
) -> anyhow::Result<StatusInventory> {
    validate_runtime_context(&cfg.context_vars, context)?;
    let include_modal =
        origin == Origin::LocalCli && (cfg.modal.is_some() || modal::has_inventory(cfg));
    let mut status = InventoryStatus::Complete;
    let mut containers = match container_status_all(cfg, origin, context).await {
        Ok(entries) => entries,
        Err(error) if include_modal => {
            tracing::warn!(%error, "container status unavailable");
            status = InventoryStatus::Partial;
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    if origin != Origin::LocalCli {
        containers.retain(|entry| !cfg.modal_targets().contains_key(&entry.target));
        for entry in &mut containers {
            origin.filter_launch(cfg, &mut entry.launch);
        }
    }
    let modal = if include_modal {
        status.modal(modal::status_all(cfg, context).await)
    } else {
        Vec::new()
    };
    Ok(StatusInventory {
        containers,
        modal,
        status,
    })
}

async fn container_status_all(
    cfg: &GatewayConfig,
    origin: Origin,
    context: &RuntimeContext,
) -> anyhow::Result<Vec<AllStatusEntry>> {
    if cfg.targets.containers.is_empty() {
        return Ok(Vec::new());
    }
    let user = UserContext::current()?;
    let container_runtime = ContainerRuntime::from_config(&cfg.runtime, &user.user, &user.home)?;
    let apple_name_candidates = if cfg.runtime.runtime_type == ContainerRuntimeType::AppleContainer
    {
        Some(apple_container_name_candidates(cfg, context)?)
    } else {
        None
    };
    let containers = container_runtime
        .list_managed_containers(
            &user.user,
            user.uid,
            context,
            apple_name_candidates.as_ref(),
        )
        .await?;
    Ok(status_all_entries(cfg, origin, containers))
}

fn apple_container_name_candidates(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
) -> anyhow::Result<AppleContainerNameCandidates> {
    let mut candidates = AppleContainerNameCandidates::default();
    for (name, target) in cfg.effective_targets()? {
        match target.mode {
            TargetMode::Fixed => match target.container_name_with_context(None, context) {
                Ok(container_name) => candidates.insert_exact(container_name),
                Err(err) if missing_context_render_error(&err) => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("render fixed target {name:?} container name"));
                }
            },
            TargetMode::Ephemeral => {
                insert_ephemeral_apple_container_candidate(
                    &mut candidates,
                    &name,
                    &target,
                    context,
                )?;
            }
        }
    }
    Ok(candidates)
}

fn insert_ephemeral_apple_container_candidate(
    candidates: &mut AppleContainerNameCandidates,
    target_name: &str,
    target: &crate::config::TargetConfig,
    context: &RuntimeContext,
) -> anyhow::Result<()> {
    const SESSION_ID_SENTINEL: &str = "__AW_GATEWAY_SESSION_ID__";

    let mut vars = Vars::new();
    vars.insert("image_slug".into(), template::image_slug(&target.image));
    vars.insert("session_id".into(), SESSION_ID_SENTINEL.into());
    context.insert_template_vars(&mut vars);
    let pattern = target
        .ephemeral_name
        .as_deref()
        .unwrap_or(DEFAULT_EPHEMERAL_NAME_PATTERN);
    let rendered = match template::render(pattern, &vars) {
        Ok(rendered) => rendered,
        Err(err) if missing_context_render_error(&err) => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("render ephemeral target {target_name:?} container name pattern")
            });
        }
    };
    let parts = rendered.split(SESSION_ID_SENTINEL).collect::<Vec<_>>();
    match parts.as_slice() {
        [exact] => candidates.insert_exact((*exact).to_string()),
        [prefix, suffix] => {
            candidates.insert_pattern((*prefix).to_string(), (*suffix).to_string());
        }
        _ => {
            anyhow::bail!(
                "ephemeral target {target_name:?} container name pattern references {{session_id}} more than once; Apple container status --all cannot safely inspect unlabeled list candidates"
            );
        }
    }
    Ok(())
}

fn missing_context_render_error(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains("unknown interpolation variable {context.")
}

#[cfg(test)]
mod tests;
