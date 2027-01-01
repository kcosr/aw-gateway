use super::failures::ContainerNotFound;
use super::host_socket_exposures::PreparedContainerInputs;
use super::session::SessionGuard;
use super::{Runtime, SessionOutcome};
use crate::config::{
    ContainerRuntimeType, IdleCleanupAction, IdleCleanupConfig, IdleCleanupOwner, LifecyclePhase,
};
use crate::runtime::{ContainerInspect, ContainerRunSpec, InstanceState};
use anyhow::{Context, ensure};
use tokio::net::TcpStream;
use tokio::time::{Duration, Instant, sleep};

#[derive(Debug)]
pub(super) enum ContainerReadinessPlan {
    ReuseRunning(ContainerInspect),
    StartStopped(ContainerInspect),
    CreateMissing,
}

#[derive(Default)]
enum StartPhase {
    #[default]
    Unchanged,
    PreparingNew,
    Uncertain,
    Rejected,
    Started,
}

#[derive(Default)]
pub(super) struct FailedStartCleanup {
    phase: StartPhase,
    runtime_id: Option<String>,
    pub(super) for_session: bool,
    pub(super) creation: Option<String>,
}

impl FailedStartCleanup {
    pub(super) fn new(for_session: bool) -> Self {
        Self {
            for_session,
            ..Self::default()
        }
    }

    pub(super) async fn run_detached(
        &mut self,
        runtime: &Runtime,
        spec: &ContainerRunSpec,
    ) -> anyhow::Result<()> {
        self.creation_result(runtime.container_runtime.run_detached(spec).await)
    }

    fn creation_result<T>(&mut self, result: anyhow::Result<T>) -> anyhow::Result<T> {
        self.phase = match &result {
            Ok(_) => StartPhase::Started,
            Err(err) if err.is::<crate::runtime::RunRejected>() => StartPhase::Rejected,
            Err(_) => StartPhase::Uncertain,
        };
        result
    }

    /// A create that outlives the controller can only leave a stopped guest.
    /// Bind its ID to the recovery record before issuing a separate start.
    pub(super) async fn start_owner(
        &mut self,
        runtime: &Runtime,
        spec: &ContainerRunSpec,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> anyhow::Result<()> {
        let engine = &runtime.container_runtime;
        if runtime.docker_owner_engine.is_some() {
            runtime.check_owner_engine().await?;
        } else {
            engine.clone().validate_recovery_endpoint().await?;
        }
        let cancelled = || cancel.is_some_and(|token| token.is_cancelled());
        ensure!(!cancelled(), "owner startup cancelled");
        let id = self.creation_result(engine.create_instance(spec).await)?;
        self.runtime_id = Some(id.clone());
        let creation = self.creation.as_deref().context("missing owner creation")?;
        runtime.pin_owner_start(creation, &id)?;
        let (created, state) = engine
            .inspect_instance(&id)
            .await?
            .context("owner container disappeared before start")?;
        ensure!(
            state == InstanceState::Created
                && created.id == id
                && runtime.creation_id(&created) == Some(creation),
            "expected the newly created, stopped owner container"
        );
        runtime.validate_labels(&created)?;
        runtime.validate_recovery_scope(&created)?;
        if runtime.docker_owner_engine.is_some() {
            engine.verify_docker_owner(&id).await?;
            runtime.check_owner_engine().await?;
        }
        ensure!(!cancelled(), "owner startup cancelled");
        engine.start(&id).await
    }

    pub(super) async fn run_if_needed(self, runtime: &Runtime, session: Option<&mut SessionGuard>) {
        match self.phase {
            StartPhase::Unchanged => return,
            // Recovery can settle a late create on a tracked instance.
            // An untracked guest only has this opportunity to roll back.
            StartPhase::Uncertain if self.creation.is_some() => return,
            StartPhase::PreparingNew => {
                if self.for_session
                    && let Some(id) = &self.creation
                {
                    runtime.discard_recovery(id);
                }
                self.cleanup_unused_workspace(runtime, session).await;
                return;
            }
            StartPhase::Started | StartPhase::Rejected | StartPhase::Uncertain => {}
        }
        let removed = if let Some(creation) = &self.creation {
            if let Err(err) = self.rollback_instance(runtime, creation).await {
                tracing::warn!(error = %err, "could not roll back container startup");
                return;
            }
            runtime.discard_recovery(creation);
            self.cleanup_failed_workspace(runtime, session).await;
            runtime.target.remove_on_stop
        } else {
            let removed = match runtime
                .cleanup_failed_start(&self.phase, self.runtime_id.as_deref())
                .await
            {
                Ok(removed) => removed,
                Err(err) => {
                    tracing::warn!(error = %err, "could not roll back untracked container startup");
                    return;
                }
            };
            if removed {
                self.cleanup_unused_workspace(runtime, session).await;
            }
            removed
        };
        if removed {
            runtime.cleanup_published_ssh_port_state();
        } else {
            runtime.remove_pending_published_ssh_port();
        }
        runtime.cleanup_control_socket_dir();
    }

    async fn cleanup_failed_workspace(
        &self,
        runtime: &Runtime,
        session: Option<&mut SessionGuard>,
    ) {
        if let Some(session) = session
            && runtime.should_cleanup_workspace(SessionOutcome::Failure)
        {
            // Rollback is complete. Release only this attempt's marker and
            // shared lock before checking whether the workspace is idle.
            session.release_workspace();
            if let Err(err) = runtime.remove_idle_workspace(None).await {
                tracing::warn!(error = %err, "could not remove workspace after failed startup");
            }
        }
    }

    // A pre-start hook can fail before a creation record exists. Only the
    // fresh-start path can reach here without having issued a runtime command.
    async fn cleanup_unused_workspace(
        &self,
        runtime: &Runtime,
        session: Option<&mut SessionGuard>,
    ) {
        if !self.for_session
            || runtime.recoverable_policy().is_none()
            || !runtime.should_cleanup_workspace(SessionOutcome::Failure)
        {
            return;
        }
        if matches!(runtime.sessions_busy(), Ok(false))
            && matches!(
                runtime
                    .container_runtime
                    .inspect(&runtime.identity.container_name)
                    .await,
                Ok(None)
            )
        {
            self.cleanup_failed_workspace(runtime, session).await;
        }
    }

    // The lifecycle lock still covers this attempt. The current session's
    // marker is present during rollback, but it holds no admission.
    async fn rollback_instance(&self, runtime: &Runtime, creation: &str) -> anyhow::Result<()> {
        runtime.check_owner_engine().await?;
        ensure!(!runtime.sessions_busy()?, "another session is active");
        if !self.for_session {
            ensure!(!runtime.has_live_markers()?, "another session is active");
        }
        let engine = &runtime.container_runtime;
        let name = &runtime.identity.container_name;
        let apple = engine.kind() == ContainerRuntimeType::AppleContainer;
        let Some((inspect, state)) = engine.inspect_instance(name).await? else {
            // Only the launcher that observed a failed run can settle this
            // miss. A killed launcher may still have a create in flight.
            ensure!(
                matches!(self.phase, StartPhase::Rejected) && self.runtime_id.is_none(),
                "failed start has no confirmed container"
            );
            return Ok(());
        };
        let id = &inspect.id;
        ensure!(
            apple || (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())),
            "expected full runtime ID"
        );
        ensure!(
            self.runtime_id
                .as_ref()
                .is_none_or(|expected| expected == id),
            "container replaced during startup"
        );
        let verify = |current: &ContainerInspect| -> anyhow::Result<()> {
            ensure!(
                current.id == *id && runtime.creation_id(current) == Some(creation),
                "container changed during failed start cleanup"
            );
            runtime.validate_labels(current)?;
            runtime.validate_recovery_scope(current)
        };
        verify(&inspect)?;
        match state {
            InstanceState::Running => {
                if apple {
                    engine.stop(id).await?;
                } else {
                    engine
                        .stop_instance(id, runtime.shutdown_wait_timeout())
                        .await?;
                }
                let Some((current, state)) = engine.inspect_instance(name).await? else {
                    ensure!(
                        engine.inspect(id).await?.is_none(),
                        "container changed during failed start cleanup"
                    );
                    return Ok(());
                };
                verify(&current)?;
                ensure!(state == InstanceState::Exited, "container did not exit");
            }
            InstanceState::Exited => {}
            InstanceState::Created if runtime.target.remove_on_stop && !apple => {}
            _ => anyhow::bail!("uncertain state after failed start"),
        }
        if runtime.target.remove_on_stop {
            if runtime.target.owner_profiles.is_some() {
                runtime.mark_owner_removing(creation, &inspect)?;
            }
            engine.rm(id).await?;
            ensure!(
                engine.inspect(id).await?.is_none() && engine.inspect(name).await?.is_none(),
                "runtime did not confirm removal after failed start"
            );
        }
        Ok(())
    }
}

impl Runtime {
    pub(super) async fn ensure_container_for_readiness_plan(
        &self,
        plan: ContainerReadinessPlan,
        failed_start_cleanup: &mut FailedStartCleanup,
        prepared: &PreparedContainerInputs,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> anyhow::Result<ContainerInspect> {
        match plan {
            ContainerReadinessPlan::ReuseRunning(existing) => {
                self.validate_labels(&existing)?;
                self.validate_recovery_scope(&existing)?;
                self.validate_exposure_manifest(&existing, prepared)?;
                Ok(existing)
            }
            ContainerReadinessPlan::StartStopped(existing) => {
                self.validate_labels(&existing)?;
                self.validate_recovery_scope(&existing)?;
                self.validate_exposure_manifest(&existing, prepared)?;
                let apple_published_ssh_port = self.apple_restart_published_ssh_port()?;
                self.run_lifecycle_phase(LifecyclePhase::PreStart, None)
                    .await?;
                self.remove_stale_control_socket_files()?;
                failed_start_cleanup.creation = self.prepare_recovery_start(
                    Some(&existing),
                    prepared,
                    failed_start_cleanup.for_session,
                )?;
                let container_id = existing.id.clone();
                failed_start_cleanup.runtime_id = Some(existing.id);
                failed_start_cleanup.phase = StartPhase::Started;
                self.start_existing_container(&container_id, apple_published_ssh_port)
                    .await?;
                self.inspect_container_after_start(failed_start_cleanup)
                    .await
            }
            ContainerReadinessPlan::CreateMissing => {
                if failed_start_cleanup.for_session && self.recoverable_policy().is_some() {
                    // Establish the probe file before a pre-start hook can fail.
                    drop(self.hold_session()?);
                }
                failed_start_cleanup.phase = StartPhase::PreparingNew;
                self.run_lifecycle_phase(LifecyclePhase::PreStart, None)
                    .await?;
                self.remove_stale_control_socket_files()?;
                self.start_container(prepared, cancel, failed_start_cleanup)
                    .await?;
                self.inspect_container_after_start(failed_start_cleanup)
                    .await
            }
        }
    }

    async fn inspect_container_after_start(
        &self,
        start: &mut FailedStartCleanup,
    ) -> anyhow::Result<ContainerInspect> {
        let (inspect, state) = self
            .container_runtime
            .inspect_instance(&self.identity.container_name)
            .await?
            .ok_or_else(ContainerNotFound::after_start)?;
        ensure!(
            self.target.owner_profiles.is_none() || state == InstanceState::Running,
            "owner container is not running after start"
        );
        if let Some(expected) = start.runtime_id.as_deref() {
            ensure!(inspect.id == expected, "container replaced during startup");
        } else {
            start.runtime_id = Some(inspect.id.clone());
        }
        Ok(inspect)
    }

    fn apple_restart_published_ssh_port(&self) -> anyhow::Result<Option<u16>> {
        if self.uses_apple_published_ssh_port_state() {
            let port = self.read_published_ssh_port()?.ok_or_else(|| {
                anyhow::anyhow!(
                    "Apple container target {:?} is stopped but published SSH port state is missing; remove and recreate the target to allocate a published SSH port",
                    self.identity.target_name
                )
            })?;
            Ok(Some(port))
        } else {
            Ok(None)
        }
    }

    async fn start_existing_container(
        &self,
        container_id: &str,
        apple_published_ssh_port: Option<u16>,
    ) -> anyhow::Result<()> {
        self.container_runtime
            .start(container_id)
            .await
            .with_context(|| {
                if let Some(port) = apple_published_ssh_port {
                    format!(
                        "start Apple container target {:?} with persisted published SSH port {port}; if the port is occupied, free it or remove and recreate the target",
                        self.identity.target_name
                    )
                } else {
                    format!("start container {:?}", self.identity.container_name)
                }
            })
    }

    pub(super) async fn apply_gateway_idle_cleanup(&self) -> anyhow::Result<()> {
        if !self.target.stop_when_idle {
            return Ok(());
        }
        let Some(cleanup) = self.target.idle_cleanup.as_ref() else {
            return Ok(());
        };
        if cleanup.owner != IdleCleanupOwner::Gateway || cleanup.action == IdleCleanupAction::None {
            return Ok(());
        }
        let idle_grace = cleanup
            .idle_grace
            .as_deref()
            .and_then(|value| crate::config::parse_duration(value).ok())
            .unwrap_or_default();
        if !idle_grace.is_zero() {
            sleep(idle_grace).await;
        }
        let _lock = self.acquire_lifecycle_lock().await?;
        if !self.active_session_markers_async().await?.is_empty() {
            return Ok(());
        }
        if self.has_preserve_process(cleanup).await? {
            tracing::info!(
                container = self.identity.container_name,
                "gateway-owned cleanup preserving container because preserve process is running"
            );
            return Ok(());
        }
        self.stop_managed_container().await
    }

    pub(super) async fn sweep_stale_cancel_markers(&self) {
        match self
            .container_runtime
            .sweep_stale_cancel_markers_once(&self.identity.container_name, &self.exec_identity())
            .await
        {
            Ok(None | Some(0)) => {}
            Ok(Some(count)) => {
                tracing::debug!(
                    container = self.identity.container_name,
                    count,
                    "removed stale container cancel markers"
                );
            }
            Err(err) => {
                tracing::warn!(
                    container = self.identity.container_name,
                    error = %err,
                    "stale container cancel marker sweep failed"
                );
            }
        }
    }

    async fn stop_managed_container(&self) -> anyhow::Result<()> {
        let Some(inspect) = self
            .container_runtime
            .inspect(&self.identity.container_name)
            .await?
        else {
            return Ok(());
        };
        if let Err(err) = self.validate_labels(&inspect) {
            tracing::warn!(
                container = self.identity.container_name,
                error = %err,
                "gateway-owned idle cleanup skipped container because access validation failed"
            );
            return Ok(());
        }
        self.stop_inspected_container(&inspect).await
    }

    pub(super) async fn stop_inspected_container(
        &self,
        inspect: &ContainerInspect,
    ) -> anyhow::Result<()> {
        self.validate_stable_labels(inspect)?;
        let container_pid = inspect.state.pid.map(|pid| pid.to_string());
        self.run_lifecycle_phase(LifecyclePhase::PreStop, container_pid.as_deref())
            .await?;
        if self.agent_control_enabled() {
            let _ = self.agent_shutdown().await;
            if let Some(current) = self.wait_for_container_exit(&inspect.id).await? {
                self.validate_stable_labels(&current)?;
                self.container_runtime.stop(&inspect.id).await?;
            }
        } else {
            self.container_runtime.stop(&inspect.id).await?;
        }
        if self.target.remove_on_stop {
            if let Some(current) = self.container_runtime.inspect(&inspect.id).await? {
                ensure!(current.id == inspect.id, "container changed during stop");
                self.validate_stable_labels(&current)?;
                self.container_runtime.rm(&inspect.id).await?;
            }
            if let Some(current) = self
                .container_runtime
                .inspect(&self.identity.container_name)
                .await?
            {
                if current.id == inspect.id {
                    anyhow::bail!("runtime did not confirm container removal");
                }
                anyhow::bail!("container changed during stop");
            }
            self.check_owner_engine().await?;
            self.cleanup_published_ssh_port_state();
        } else if let Some(current) = self
            .container_runtime
            .inspect(&self.identity.container_name)
            .await?
        {
            ensure!(current.id == inspect.id, "container changed during stop");
        }
        self.run_lifecycle_phase(LifecyclePhase::PostStop, container_pid.as_deref())
            .await?;
        self.cleanup_control_socket_dir();
        Ok(())
    }

    async fn wait_for_container_exit(
        &self,
        container_id: &str,
    ) -> anyhow::Result<Option<ContainerInspect>> {
        let timeout = self.shutdown_wait_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            let Some(inspect) = self.container_runtime.inspect(container_id).await? else {
                return Ok(None);
            };
            ensure!(
                inspect.id == container_id,
                "container changed while waiting for exit"
            );
            self.validate_stable_labels(&inspect)?;
            if !inspect.state.running {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Ok(Some(inspect));
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    fn shutdown_wait_timeout(&self) -> Duration {
        self.target
            .idle_cleanup
            .as_ref()
            .and_then(|cleanup| cleanup.shutdown_timeout.as_deref())
            .and_then(|value| crate::config::parse_duration(value).ok())
            .unwrap_or_else(|| Duration::from_secs(10))
    }

    async fn has_preserve_process(&self, cleanup: &IdleCleanupConfig) -> anyhow::Result<bool> {
        let exec_user = self.exec_identity();
        for process in &cleanup.preserve_processes {
            let code = self
                .container_runtime
                .exec_quiet(
                    &self.identity.container_name,
                    &exec_user,
                    ["pgrep", "-x", process.as_str()],
                )
                .await?;
            if code == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn wait_published_ssh_ready(&self) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(endpoint) = self.published_ssh_endpoint().await?
                && TcpStream::connect((endpoint.host.as_str(), endpoint.port))
                    .await
                    .is_ok()
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(self.published_ssh_readiness_timeout_error());
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    pub(super) fn published_ssh_readiness_timeout_error(&self) -> anyhow::Error {
        if self.uses_apple_published_ssh_port_state() {
            match self.read_published_ssh_port() {
                Ok(Some(port)) => anyhow::anyhow!(
                    "Apple container target {:?} persisted published SSH port {port} did not become ready; Apple may not have restored the publish mapping after container start, or the port may be occupied. Remove and recreate the target, or free the port and retry.",
                    self.identity.target_name
                ),
                Ok(None) => anyhow::anyhow!(
                    "Apple container target {:?} published SSH port did not become ready because published port state is missing; remove and recreate the target to allocate a published SSH port",
                    self.identity.target_name
                ),
                Err(err) => anyhow::anyhow!(
                    "published container SSH port did not become ready and published port state could not be read: {err:#}"
                ),
            }
        } else {
            anyhow::anyhow!("published container SSH port did not become ready")
        }
    }

    async fn cleanup_failed_start(
        &self,
        phase: &StartPhase,
        expected_runtime_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let name = &self.identity.container_name;
        let Some(inspect) = self.container_runtime.inspect(name).await? else {
            ensure!(
                !matches!(phase, StartPhase::Uncertain),
                "untracked container creation may still be in progress"
            );
            if let Some(expected) = expected_runtime_id {
                ensure!(
                    self.container_runtime.inspect(expected).await?.is_none(),
                    "container changed during failed start cleanup"
                );
            }
            return Ok(true);
        };
        if let Some(expected) = expected_runtime_id {
            ensure!(inspect.id == expected, "container replaced during startup");
        }
        self.validate_labels(&inspect)?;
        if let Err(err) = self.container_runtime.stop(&inspect.id).await {
            tracing::warn!(
                container = name,
                error = %err,
                "failed to stop container after startup failure"
            );
        }
        if self.target.remove_on_stop {
            if let Some(current) = self.container_runtime.inspect(&inspect.id).await? {
                ensure!(
                    current.id == inspect.id,
                    "container changed during failed start cleanup"
                );
                self.validate_labels(&current)?;
                self.container_runtime.rm(&inspect.id).await?;
            }
            if let Some(current) = self.container_runtime.inspect(name).await? {
                if current.id == inspect.id {
                    anyhow::bail!("runtime did not confirm container removal");
                }
                anyhow::bail!("container changed during failed start cleanup");
            }
        } else if let Some(current) = self.container_runtime.inspect(name).await? {
            ensure!(
                current.id == inspect.id,
                "container changed during failed start cleanup"
            );
        }
        Ok(self.target.remove_on_stop)
    }
}

pub(super) fn readiness_plan(
    inspect: Option<(ContainerInspect, InstanceState)>,
) -> anyhow::Result<ContainerReadinessPlan> {
    match inspect {
        Some((inspect, InstanceState::Removing)) => anyhow::bail!(
            "container {:?} is currently being removed and cannot be started or reused",
            inspect.name
        ),
        Some((inspect, _)) if inspect.state.running => {
            Ok(ContainerReadinessPlan::ReuseRunning(inspect))
        }
        Some((inspect, _)) => Ok(ContainerReadinessPlan::StartStopped(inspect)),
        None => Ok(ContainerReadinessPlan::CreateMissing),
    }
}
