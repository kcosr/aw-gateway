use super::{Record, Report, Runtime, Stage};
use crate::config::{ContainerRuntimeType, LifecyclePhase};
use crate::runtime::{ContainerInspect, InstanceState};
use anyhow::{Context, ensure};
use tokio::time::{Duration, Instant, sleep};

impl Runtime {
    pub(super) async fn finish_post_stop(
        &self,
        record: &mut Record,
        pid: Option<&str>,
    ) -> anyhow::Result<()> {
        if record.post_stop_pending {
            // Never replay a saved PID after a crash. The host can reuse it.
            if pid.is_none() {
                for step in self
                    .target
                    .lifecycle_steps
                    .iter()
                    .filter(|s| s.phase == LifecyclePhase::PostStop)
                {
                    for arg in &step.command {
                        ensure!(
                            !crate::template::referenced_keys(arg)?.contains(&"container_pid"),
                            "cannot retry post_stop step {:?} with a stale {{container_pid}}. Check the hook and run explicit remove to retire the record",
                            step.name
                        );
                    }
                }
            }
            self.run_lifecycle_phase(LifecyclePhase::PostStop, pid)
                .await?;
            record.post_stop_pending = false;
            record.save(self)?;
        }
        Ok(())
    }

    async fn verified_state(
        &self,
        record: &Record,
        id: &str,
    ) -> anyhow::Result<Option<InstanceState>> {
        let Some((current, state)) = self.container_runtime.inspect_instance(id).await? else {
            return Ok(None);
        };
        record.verify(self, &current)?;
        ensure!(
            matches!(
                state,
                InstanceState::Created | InstanceState::Running | InstanceState::Exited
            ),
            "container changed state during cleanup"
        );
        Ok(Some(state))
    }

    /// Returns true when the runtime also removed the instance (e.g. --rm).
    async fn stop_recorded(&self, record: &mut Record, id: &str) -> anyhow::Result<bool> {
        // Hooks may run for some time. Check again before sending shutdown.
        let state = self
            .verified_state(record, id)
            .await?
            .context("recorded container disappeared before stop")?;
        record.stage = Stage::Stopping;
        record.post_stop_pending = self
            .target
            .lifecycle_steps
            .iter()
            .any(|step| step.phase == LifecyclePhase::PostStop);
        record.save(self)?;
        if state == InstanceState::Exited {
            return Ok(false);
        }
        if self.agent_control_enabled() && self.agent_shutdown().await.is_ok() {
            let started = Instant::now();
            while started.elapsed() < record.timeout {
                match self.verified_state(record, id).await? {
                    None => return Ok(true),
                    Some(InstanceState::Exited) => return Ok(false),
                    _ => sleep(Duration::from_millis(100)).await,
                }
            }
        }
        self.container_runtime
            .stop_instance(id, record.timeout)
            .await?;
        match self.verified_state(record, id).await? {
            None => Ok(true),
            Some(InstanceState::Exited) => Ok(false),
            _ => anyhow::bail!("runtime did not confirm container exit"),
        }
    }

    /// Gateway holds protect every admission. A live bridge can additionally
    /// report inbound SSH activity. Outbound relay traffic is guest work.
    pub(super) async fn bridge_busy(&self, normal_exit: bool) -> anyhow::Result<bool> {
        if !self.agent_control_enabled() || self.ssh_socket_endpoint().is_none() {
            return Ok(false);
        }
        for attempt in 0..=1 {
            match self.agent_status().await {
                Ok(status) => {
                    let bridge = status.ssh_bridge;
                    if bridge.active_sessions == 0 && bridge.active_streams == 0 {
                        return Ok(false);
                    }
                    if !normal_exit || attempt == 1 {
                        return Ok(true);
                    }
                    // The last CLI operation may be closing its own stream.
                    sleep(Duration::from_millis(100)).await;
                }
                Err(error) if normal_exit => {
                    tracing::warn!(%error, "SSH bridge unavailable during normal cleanup");
                    return Ok(false);
                }
                Err(error) => return Err(error.context("check SSH bridge before recovery")),
            }
        }
        Ok(true)
    }

    /// Returns true only after confirmed teardown. The caller holds the
    /// lifecycle lock through the final check and any workspace handling.
    pub(super) async fn teardown(
        &self,
        record: &mut Record,
        inspect: &ContainerInspect,
        state: InstanceState,
        dry_run: bool,
        report: &mut Report,
    ) -> anyhow::Result<bool> {
        let id = &inspect.id;
        let apple = self.container_runtime.kind() == ContainerRuntimeType::AppleContainer;
        if apple && dry_run {
            report.skip("apple_report_only");
            return Ok(false);
        }
        let running = state == InstanceState::Running;
        if state == InstanceState::Created {
            // An interrupted create can still turn into a running container.
            // Only a successful, non-forced removal can settle it here.
            ensure!(record.remove && !apple, "container creation is incomplete");
        }
        ensure!(
            record.stage != Stage::Removed,
            "a removed container reappeared"
        );
        if running {
            ensure!(
                record.stage != Stage::Removing,
                "container restarted during removal"
            );
            for process in &record.preserve {
                if self
                    .container_runtime
                    .preserve_process(id, &self.exec_identity(), process)
                    .await?
                {
                    report.skip("preserve_process");
                    return Ok(false);
                }
            }
        }
        if dry_run {
            report.decision = if record.remove {
                "would_remove"
            } else if running {
                "would_stop"
            } else if record.post_stop_pending {
                "would_finish_post_stop"
            } else {
                "already_stopped"
            };
            return Ok(false);
        }
        if apple && running {
            // Only normal in-process cleanup can reach this path.
            self.stop_inspected_container(inspect).await?;
            return Ok(true);
        }
        let pid = inspect
            .state
            .pid
            .filter(|pid| running && *pid > 0)
            .map(|pid| pid.to_string());
        if running {
            self.run_lifecycle_phase(LifecyclePhase::PreStop, pid.as_deref())
                .await?;
            report.removed = self.stop_recorded(record, id).await?;
            report.stopped = true;
        }
        if record.remove && !report.removed {
            ensure!(
                matches!(
                    self.verified_state(record, id).await?,
                    Some(InstanceState::Exited | InstanceState::Created)
                ),
                "refusing to remove a container that is not stopped"
            );
            record.stage = Stage::Removing;
            record.save(self)?;
            self.container_runtime.rm(id).await?;
            ensure!(
                self.container_runtime.inspect(id).await?.is_none(),
                "runtime did not confirm removal"
            );
            report.removed = true;
        }
        // A replacement by another tool must never inherit filesystem cleanup.
        let current = self
            .container_runtime
            .inspect_instance(&record.container)
            .await?;
        self.check_owner_engine().await?;
        match current {
            None if report.removed => {
                record.stage = Stage::Removed;
                record.save(self)?;
            }
            Some((current, InstanceState::Exited)) if !report.removed => {
                record.verify(self, &current)?
            }
            _ => anyhow::bail!("container changed before finishing cleanup"),
        }
        self.finish_post_stop(record, pid.as_deref()).await?;
        if report.removed {
            self.cleanup_published_ssh_port_state();
        }
        self.cleanup_control_socket_dir();
        report.decision = if report.removed {
            "removed"
        } else if report.stopped {
            "stopped"
        } else {
            "already_stopped"
        };
        Ok(true)
    }
}
