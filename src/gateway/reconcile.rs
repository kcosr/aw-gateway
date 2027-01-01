//! Local, explicit replay of Gateway-owned lifecycle work. The private records
//! are the entire inventory. Runtime listings and status markers never add work.
mod record;
mod teardown;

use super::{
    GatewayConfig, Runtime, RuntimeContext, SessionOutcome, UserContext, model::InventoryStatus,
    session::SessionGuard,
};
use crate::cli::ReconcileArgs;
use crate::config::{ContainerRuntimeType, WorkspaceCleanup};
use crate::fileutil::remove_if_exists;
use crate::runtime::{ContainerInspect, InstanceState};
use anyhow::{Context, ensure};
pub(super) use record::Admission;
use record::{IdleSince, Record, Stage};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default, Serialize)]
struct Report {
    target: String,
    session_id: String,
    container: String,
    runtime_id: Option<String>,
    decision: &'static str,
    reason: String,
    grace_remaining_ms: u128,
    stopped: bool,
    removed: bool,
    workspace_action: &'static str,
}

impl Report {
    fn new(record: &Record) -> Self {
        Self {
            target: record.target.clone(),
            session_id: record.session_id.clone(),
            container: record.container.clone(),
            runtime_id: record.runtime_id.clone(),
            workspace_action: "preserved",
            ..Self::default()
        }
    }

    fn skip(&mut self, reason: &str) {
        self.decision = "skipped";
        self.reason = reason.to_owned();
    }

    fn error(&mut self, error: anyhow::Error) {
        self.decision = "error";
        self.reason = format!("{error:#}");
    }
}

fn inventory(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

pub(super) async fn run(
    cfg: GatewayConfig,
    args: ReconcileArgs,
    context: RuntimeContext,
) -> anyhow::Result<()> {
    ensure!(
        args.target.is_some() != args.all,
        "choose a target or --all"
    );
    let modal_target = args
        .target
        .as_ref()
        .is_some_and(|name| cfg.modal_targets().contains_key(name));
    if let Some(name) = &args.target {
        ensure!(
            modal_target || cfg.targets.containers.contains_key(name),
            "unknown target {name:?}"
        );
    }
    if !context.is_empty() {
        crate::context::validate_runtime_context(&cfg.context_vars, &context)?;
    }
    let include_modal =
        modal_target || (args.all && (cfg.modal.is_some() || super::modal::has_inventory(&cfg)));
    let mut status = InventoryStatus::Complete;
    let results = if modal_target {
        Vec::new()
    } else {
        match reconcile_containers(&cfg, &args, &context).await {
            Ok(results) => results,
            Err(error) if include_modal => {
                tracing::warn!(%error, "container cleanup inventory unavailable");
                status = InventoryStatus::Partial;
                Vec::new()
            }
            Err(error) => return Err(error),
        }
    };
    if results.iter().any(|r| r.decision == "error") {
        status = InventoryStatus::Partial;
    }
    let modal = if include_modal {
        status.modal(
            super::modal::reconcile(&cfg, &context, args.target.as_deref(), args.dry_run).await,
        )
    } else {
        Vec::new()
    };
    if args.json {
        let mut entries = results
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        entries.extend(modal);
        entries.extend(status.error_row(true));
        println!(
            "{}",
            serde_json::json!({"dry_run":args.dry_run,"results":entries})
        );
    } else if status == InventoryStatus::Complete && results.is_empty() && modal.is_empty() {
        println!("No pending cleanup records.");
    } else {
        for result in &results {
            println!(
                "{} {} {} {} {} id={} stopped={} removed={} workspace={} grace_remaining_ms={}",
                result.target,
                result.session_id,
                result.container,
                result.decision,
                result.reason,
                result.runtime_id.as_deref().unwrap_or("-"),
                result.stopped,
                result.removed,
                result.workspace_action,
                result.grace_remaining_ms
            );
        }
        for result in modal {
            let field = |name: &str| result[name].as_str().unwrap_or("-");
            println!(
                "{} {} modal {} {} cleanup_pending={}",
                field("target"),
                field("session_id"),
                field("decision"),
                field("reason"),
                result["cleanup_pending"],
            );
        }
        if status == InventoryStatus::StateVersion {
            println!("Modal inventory error: state_version (inspect)");
        }
    }
    status.finish("one or more cleanup records could not be reconciled")
}

async fn reconcile_containers(
    cfg: &GatewayConfig,
    args: &ReconcileArgs,
    context: &RuntimeContext,
) -> anyhow::Result<Vec<Report>> {
    let dir = record::directory(&UserContext::current()?, cfg);
    let mut results = Vec::new();
    for path in inventory(&dir)? {
        let record = match Record::read(&path) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) => {
                let mut report = Report::default();
                report.error(error.context(format!("read {}", path.display())));
                results.push(report);
                continue;
            }
        };
        if args
            .target
            .as_ref()
            .is_some_and(|name| name != &record.target)
            || (!context.is_empty() && context.as_map() != &record.context)
        {
            continue;
        }
        let mut report = Report::new(&record);
        if let Err(error) = reconcile_one(cfg, record, args.dry_run, &mut report).await {
            report.error(error);
        }
        results.push(report);
    }
    Ok(results)
}

async fn reconcile_one(
    cfg: &GatewayConfig,
    snapshot: Record,
    dry_run: bool,
    report: &mut Report,
) -> anyhow::Result<()> {
    let mut rt = Runtime::from_config(
        cfg.clone(),
        Some(&snapshot.target),
        Some(snapshot.session_id.clone()),
        false,
        None,
        RuntimeContext::from_map(snapshot.context.clone()),
    )
    .await?;
    snapshot.matches_runtime(&rt)?;
    let Some(_lock) = rt.try_lifecycle_lock()? else {
        report.skip("busy");
        return Ok(());
    };
    // Re-read under the same lock that serializes all starts and admissions.
    let Some(mut record) = Record::read(&rt.record_path(&snapshot.creation))?
        .filter(|r| r.generation == snapshot.generation)
    else {
        report.skip("changed");
        return Ok(());
    };
    record.matches_runtime(&rt)?;
    let Some(policy) = rt.recoverable_policy() else {
        report.skip("policy");
        return Ok(());
    };
    record.merge_policy(policy, rt.target.remove_on_stop)?;
    if rt.sessions_busy()? || rt.has_live_markers()? {
        report.skip("active");
        return Ok(());
    }
    if rt.container_runtime.kind() == ContainerRuntimeType::AppleContainer {
        ensure!(dry_run, "Apple Container supports only reconcile --dry-run");
    }
    rt.container_runtime.validate_recovery_endpoint().await?;
    rt.finish_cleanup(&mut record, dry_run, None, report).await
}

impl Runtime {
    /// An explicit remove can resolve a pending start that never appeared, or
    /// an instance removed by another tool. A sweep cannot infer this from a miss.
    pub(super) async fn retire_absent_recovery(&self) -> anyhow::Result<()> {
        let Some(session_id) = &self.identity.session_id else {
            return Ok(());
        };
        for path in inventory(&record::directory(&self.identity.user, &self.cfg))? {
            let Ok(Some(record)) = Record::read(&path) else {
                continue;
            };
            if record.container != self.identity.container_name
                || record.target != self.identity.target_name
                || record.session_id != *session_id
                || record.context != *self.context.as_map()
            {
                continue;
            }
            record.matches_identity(self)?;
            record.matches_endpoint(self)?;
            let mut runtime = self.container_runtime.clone();
            runtime.validate_recovery_endpoint().await?;
            ensure!(
                runtime.inspect(&record.container).await?.is_none(),
                "container appeared during remove"
            );
            if let Some(id) = &record.runtime_id {
                ensure!(
                    runtime.inspect(id).await?.is_none(),
                    "recorded container was renamed"
                );
            }
            self.check_owner_engine().await?;
            remove_if_exists(&path)?;
        }
        Ok(())
    }

    /// Explicit stop runs the hooks itself. A still-admitted operation must
    /// retain its normal workspace cleanup responsibility until it exits.
    pub(super) async fn note_explicit_stop(
        &self,
        inspect: &ContainerInspect,
    ) -> anyhow::Result<()> {
        let Some(id) = self.creation_id(inspect).filter(|id| record::valid_id(id)) else {
            return Ok(());
        };
        let path = self.record_path(id);
        let Some(mut record) = Record::read(&path)? else {
            return Ok(());
        };
        // Explicit stop already checked stable labels. It remains available
        // after changes that would prevent reuse of the workspace or agent.
        record.matches_identity(self)?;
        record.verify_instance(self, inspect)?;
        if !self.sessions_busy()? {
            self.check_owner_engine().await?;
            return remove_if_exists(&path);
        }
        record.stage = match self
            .container_runtime
            .inspect_instance(&record.container)
            .await?
        {
            None if self.container_runtime.inspect(&inspect.id).await?.is_none() => Stage::Removed,
            Some((current, InstanceState::Exited)) => {
                record.verify_instance(self, &current)?;
                Stage::Stopping
            }
            _ => anyhow::bail!("container changed during explicit stop"),
        };
        self.check_owner_engine().await?;
        record.post_stop_pending = false;
        record.save(self)
    }

    /// Drop this session under the admission lock. Only the last holder starts
    /// grace. Never sleep while holding the lifecycle lock.
    pub(super) async fn finish_tracked(
        &self,
        session: SessionGuard,
        outcome: SessionOutcome,
    ) -> anyhow::Result<()> {
        let lock = self.acquire_lifecycle_lock().await?;
        let path = self.record_path(&session.recovery.as_ref().unwrap().creation);
        drop(session);
        let owner = self.target.owner_profiles.is_some();
        let Some(mut record) = Record::read(&path)? else {
            ensure!(!owner, "missing owner recovery record");
            return Ok(());
        };
        record.matches_session(self)?;
        if self.sessions_busy()? || self.has_live_markers()? {
            ensure!(!owner, "owner session still busy");
            return Ok(());
        }
        if owner {
            self.finish_cleanup(&mut record, false, Some(outcome), &mut Report::default())
                .await?;
            ensure!(
                !path.try_exists()?
                    && self
                        .container_runtime
                        .inspect(&record.container)
                        .await?
                        .is_none(),
                "owner removal unconfirmed"
            );
            return Ok(());
        }
        if record.stage == Stage::Active && !record.grace.is_zero() {
            record.idle_since = Some(IdleSince::now()?);
            record.save(self)?;
            drop(lock);
            tokio::time::sleep(record.grace).await;
            let _lock = self.acquire_lifecycle_lock().await?;
            let Some(mut current) = Record::read(&path)? else {
                return Ok(());
            };
            if current.generation != record.generation
                || self.sessions_busy()?
                || self.has_live_markers()?
            {
                return Ok(());
            }
            current.matches_session(self)?;
            return self
                .finish_cleanup(&mut current, false, Some(outcome), &mut Report::default())
                .await;
        }
        self.finish_cleanup(&mut record, false, Some(outcome), &mut Report::default())
            .await
    }

    async fn finish_cleanup(
        &self,
        record: &mut Record,
        dry_run: bool,
        outcome: Option<SessionOutcome>,
        report: &mut Report,
    ) -> anyhow::Result<()> {
        self.check_owner_engine().await?;
        let Some((inspect, state)) = self
            .container_runtime
            .inspect_instance(&record.container)
            .await?
        else {
            // An initial miss (including a delayed create) proves nothing.
            // Only resume the final steps of an already verified removal.
            let id = record
                .runtime_id
                .as_deref()
                .filter(|_| record.stage != Stage::Active)
                .context("recorded instance absent before a verified removal")?;
            ensure!(
                self.container_runtime.inspect(id).await?.is_none(),
                "recorded container was renamed"
            );
            report.decision = if dry_run && record.post_stop_pending {
                "would_finish_post_stop"
            } else {
                "already_absent"
            };
            if dry_run {
                if self.target.workspace.cleanup == WorkspaceCleanup::Always {
                    report.workspace_action = "deferred";
                }
                return Ok(());
            }
            self.check_owner_engine().await?;
            self.finish_post_stop(record, None).await?;
            self.cleanup_published_ssh_port_state();
            self.cleanup_control_socket_dir();
            // Only an explicit stop with a verified removal can authorize the
            // original session's normal workspace cleanup on an absent guest.
            let outcome = outcome.filter(|_| record.stage == Stage::Removed);
            return self.complete_record(record, outcome, report).await;
        };
        if self
            .creation_id(&inspect)
            .is_some_and(|id| id != record.creation)
            && let Some(old_id) = &record.runtime_id
            && old_id != &inspect.id
        {
            self.validate_labels(&inspect)?;
            self.validate_recovery_scope(&inspect)?;
            ensure!(
                self.container_runtime.inspect(old_id).await?.is_none(),
                "recorded container was renamed"
            );
            report.skip("superseded");
            if !dry_run {
                remove_if_exists(&self.record_path(&record.creation))?;
            }
            return Ok(());
        }
        record.verify(self, &inspect)?;
        report.runtime_id = Some(inspect.id.clone());
        if record.runtime_id.is_none() {
            record.runtime_id = Some(inspect.id.clone());
            if !dry_run {
                record.save(self)?;
            }
        }
        ensure!(
            matches!(
                state,
                InstanceState::Created | InstanceState::Running | InstanceState::Exited
            ),
            "container is neither running nor exited"
        );
        if state == InstanceState::Running && self.bridge_busy(outcome.is_some()).await? {
            if !dry_run && record.idle_since.take().is_some() {
                record.save(self)?;
            }
            tracing::info!(container = %record.container, "leaving cleanup pending while SSH is active");
            report.skip("active");
            return Ok(());
        }
        if outcome.is_none() && record.stage == Stage::Active && !record.grace.is_zero() {
            let now = IdleSince::now()?;
            let elapsed = record
                .idle_since
                .as_ref()
                .and_then(|since| since.elapsed(&now));
            if elapsed.is_none() && !dry_run {
                record.idle_since = Some(now);
                record.save(self)?;
            }
            let remaining = record.grace.saturating_sub(elapsed.unwrap_or_default());
            if !remaining.is_zero() {
                report.decision = "deferred";
                report.reason = "idle_grace".into();
                report.grace_remaining_ms = remaining.as_millis();
                return Ok(());
            }
        }
        if dry_run && self.target.workspace.cleanup == WorkspaceCleanup::Always {
            report.workspace_action = "deferred";
        }
        if !self
            .teardown(record, &inspect, state, dry_run, report)
            .await?
        {
            return Ok(());
        }
        self.complete_record(record, outcome, report).await
    }

    async fn complete_record(
        &self,
        record: &Record,
        outcome: Option<SessionOutcome>,
        report: &mut Report,
    ) -> anyhow::Result<()> {
        self.check_owner_engine().await?;
        if let Some(outcome) = outcome {
            if self.should_cleanup_workspace(outcome) {
                self.remove_idle_workspace(Some(&record.creation)).await?;
            }
        } else if self.target.workspace.cleanup == WorkspaceCleanup::Always {
            // Recovery has no exclusive proof for deleting host workspace data.
            report.workspace_action = "deferred";
        }
        remove_if_exists(&self.record_path(&record.creation))
            .context("retire completed cleanup record")
    }
}
