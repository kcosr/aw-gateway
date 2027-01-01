use super::{
    Action, Delivery, Duration, Phase, Record, Result, Session, Stamp, State, Streams, bridge,
    category, refused, stopping, store,
};
use crate::gateway::ops::builder::{ResourceError, select_resources};
use bridge::Event;

const STARTUP: Duration = Duration::from_secs(300);
const STREAM_GUARD: u64 = 5;
const SHUTDOWN_GUARD: u64 = 30;

// The pinned helper separates the mutation RPC from readiness, streaming
// and cleanup. A conflict may be a retried request that already succeeded.
fn rejected(error: &anyhow::Error, stage: &str) -> bool {
    bridge::stage(error) == Some(stage)
        && matches!(category(error), "invalid" | "not_found" | "auth")
}

fn remaining(record: &Record, limit: Duration) -> Result<Duration> {
    let elapsed = record
        .created_at
        .elapsed()
        .ok_or_else(|| refused("clock_changed"))?;
    Ok(limit.saturating_sub(elapsed))
}

fn startup_budget(record: &Record) -> Result<Duration> {
    let left = remaining(
        record,
        STARTUP.min(Duration::from_secs(record.max_lifetime_seconds)),
    )?;
    if left.is_zero() {
        return Err(refused("startup_expired"));
    }
    Ok(left)
}

fn command_budget(record: &Record, requested: Duration) -> Result<Duration> {
    let left = remaining(record, Duration::from_secs(record.max_lifetime_seconds))?;
    guarded_budget(left, requested)
}

fn guarded_budget(left: Duration, requested: Duration) -> Result<Duration> {
    let seconds = left.as_secs().saturating_sub(SHUTDOWN_GUARD + STREAM_GUARD);
    if seconds == 0 {
        return Err(refused("insufficient_time"));
    }
    Ok(requested.min(Duration::from_secs(seconds)))
}

impl Session<'_> {
    pub(super) async fn foreground(&self, action: Action, streams: Streams) -> Result<i32> {
        let (up, generated) = match &action {
            Action::Up { generated, .. } => (true, *generated),
            _ => (false, false),
        };
        // Only the owner command may create or use an owner's guest.
        if self.target.is_some_and(|t| t.owner_profiles.is_some()) {
            return Err(refused("owner_session"));
        }
        if !up {
            let meta = self
                .store
                .metadata(false)?
                .ok_or_else(|| refused("untracked"))?;
            if meta.receipt(&self.id)?.is_some() {
                return Err(refused("session_ended"));
            }
            let record = meta.get(&self.id)?.ok_or_else(|| refused("untracked"))?;
            // A live owner holds the operation lock. Waiting would not help.
            if record.owner.is_some() {
                return Err(refused("owner_session"));
            }
        }
        let operation = self.store.try_operation(&self.id, up)?.ok_or_else(|| {
            refused(if generated {
                "session_collision"
            } else {
                "busy"
            })
        })?;
        let existing = {
            let meta = self
                .store
                .metadata(up)?
                .ok_or_else(|| refused("untracked"))?;
            if meta.receipt(&self.id)?.is_some() {
                return Err(refused(if generated {
                    "session_collision"
                } else {
                    "session_ended"
                }));
            }
            meta.get(&self.id)?
        };
        if let Some(record) = &existing {
            if generated {
                return Err(refused("session_collision"));
            }
            if record.owner.is_some() {
                return Err(refused("owner_session"));
            }
            self.check_authority(record)?;
            if stopping(record) {
                return Err(refused("stop_requested"));
            }
        }
        if let Action::Up { vars, .. } = &action {
            if let Some(record) = existing.as_ref().filter(|r| r.phase != Phase::Checking) {
                // Issued input is a subset assertion even after the operator
                // changes the menu. Check it before polling or rejoining.
                let selected = record.selection().values();
                for (name, value) in vars {
                    if selected.get(name) != Some(value) {
                        return Err(ResourceError {
                            reason: "resource_conflict",
                            field: name.clone(),
                        }
                        .into());
                    }
                }
            } else {
                let selected = select_resources(self.target()?, vars)?;
                let mut record = self
                    .reserve(&operation, existing.as_ref(), &selected)
                    .await?;
                self.provision(&mut record).await?;
                return Ok(0);
            }
        }
        let mut record = existing.ok_or_else(|| refused("untracked"))?;
        // A detached result remains recoverable after a configuration edit,
        // even when the edit prevents new execution.
        if record.phase == Phase::Executing {
            self.rejoin(&mut record).await?;
        }
        if let Some(reason) = self.contract_failure(&record) {
            return Err(refused(reason));
        }
        match record.phase {
            Phase::Creating | Phase::Starting if up => {
                self.start(&mut record).await?;
                return Ok(0);
            }
            Phase::Ready => {}
            _ => return Err(refused("startup_incomplete")),
        }
        match action {
            Action::Up { .. } => {
                let state = self.observe(&record, false).await?;
                self.verify_ready(&record, &state)?;
                Ok(0)
            }
            Action::Exec {
                argv,
                cwd,
                env,
                launch,
            } => {
                let sandbox_id = record
                    .sandbox_id
                    .clone()
                    .ok_or_else(|| refused("state_missing"))?;
                let job = bridge::Command {
                    sandbox_id: &sandbox_id,
                    argv: &argv,
                    cwd: &cwd,
                    env: &env,
                };
                self.command(&mut record, job, streams, launch).await
            }
            _ => unreachable!("only up and exec take the operation lock"),
        }
    }

    fn verify_ready(&self, record: &Record, state: &State) -> Result<()> {
        self.require_current(record)?;
        if state.state == "terminated" {
            self.retire(
                record,
                state.termination_reason.as_deref().unwrap_or("unknown"),
            )?;
            return Err(refused("session_ended"));
        }
        if state.state != "ready" {
            return Err(refused("not_ready"));
        }
        Ok(())
    }

    // A stop may have committed while the provider was creating the VM.
    // Attach this ID only to our generation, preserving a pending stop.
    fn record_id(&self, record: &mut Record, id: &str) -> Result<()> {
        let meta = self.metadata()?;
        let current = meta
            .get(&self.id)?
            .ok_or_else(|| refused("session_ended"))?;
        if record.generation != current.generation
            || current
                .sandbox_id
                .as_deref()
                .is_some_and(|known| known != id)
        {
            return Err(refused("ownership"));
        }
        let mut next = current.clone();
        if next.sandbox_id.is_none() {
            next.sandbox_id = Some(id.into());
            if !stopping(&next) {
                next.phase = Phase::Starting;
            }
            meta.commit(&current, &mut next)?;
        }
        *record = next;
        Ok(())
    }

    /// Why this failed startup cannot have created a sandbox, if that is certain.
    pub(super) fn never_created(&self, error: &anyhow::Error) -> Option<&'static str> {
        if rejected(error, "create") {
            return Some("create_rejected");
        }
        // The helper cannot act on an authorization that was not sent in full.
        // A service needs that settled, because it never resumes a startup.
        (self.service.is_some() && bridge::stage(error) == Some("authorize"))
            .then_some("not_started")
    }

    pub(super) async fn provision(&self, record: &mut Record) -> Result<()> {
        let generation = record.generation.clone();
        let resources = record.resources.clone();
        let client = self.bridge(&generation);
        let mut allocated = None;
        let result = client
            .create(
                self.target()?,
                &resources,
                startup_budget(record)?,
                |event| match event {
                    Event::Prepared => self.change(record, |r| r.phase = Phase::Creating),
                    Event::Created(id) => {
                        allocated = Some(id.to_owned());
                        self.record_id(record, id)?;
                        if stopping(record) {
                            return Err(refused("stop_requested"));
                        }
                        Ok(())
                    }
                    _ => Err(refused("protocol")),
                },
            )
            .await;
        if let Err(error) = &result {
            if let Some(id) = allocated
                && record.sandbox_id.is_none()
            {
                // A failed journal write after creation must not leak compute.
                // Keep the existing intent if we cannot commit the observation.
                if let Ok(state) = client.terminate(&id).await
                    && state.state == "terminated"
                {
                    let _ = self.retire(
                        record,
                        state.termination_reason.as_deref().unwrap_or("unknown"),
                    );
                }
            } else if record.phase == Phase::Checking {
                // A service saved this generation. Its cleanup needs to find it.
                if self.service.is_none() {
                    let _ = self.metadata()?.discard(record);
                }
            } else if record.sandbox_id.is_none()
                && let Some(reason) = self.never_created(error)
            {
                // Also honor a racing stop for this exact generation. No
                // provider ID or confirmation can arrive after rejection.
                let meta = self.metadata()?;
                if let Some(current) = meta.get(&self.id)?
                    && current.generation == record.generation
                    && current.sandbox_id.is_none()
                {
                    meta.retire(&current, reason, Stamp::now()?.unix_ms)?;
                }
            }
        }
        self.finish_start(record, result).await
    }

    pub(super) async fn recover_id(&self, record: &mut Record) -> Result<()> {
        if record.sandbox_id.is_some() {
            return Ok(());
        }
        if record.previous_phase.unwrap_or(record.phase) != Phase::Creating {
            return Err(refused("startup_incomplete"));
        }
        let state = match self.client(record)?.recover().await {
            Ok(state) => state,
            Err(error) => {
                let _ = self.change(record, |r| r.reason = Some(category(&error).into()));
                return Err(error);
            }
        };
        self.record_id(record, &state.sandbox_id)?;
        if state.state == "terminated" {
            self.retire(
                record,
                state.termination_reason.as_deref().unwrap_or("unknown"),
            )?;
            return Err(refused("session_ended"));
        }
        Ok(())
    }

    pub(super) async fn start(&self, record: &mut Record) -> Result<()> {
        self.recover_id(record).await?;
        if stopping(record) {
            return Err(refused("stop_requested"));
        }
        let result = match startup_budget(record) {
            Ok(budget) => {
                self.client(record)?
                    .ready(record.sandbox_id.as_deref().unwrap(), budget)
                    .await
            }
            Err(error) => Err(error),
        };
        self.finish_start(record, result).await
    }

    async fn finish_start(&self, record: &mut Record, result: Result<State>) -> Result<()> {
        let outcome = result.and_then(|state| self.verify_ready(record, &state));
        match outcome {
            Ok(()) => self.change(record, |r| {
                r.phase = Phase::Ready;
                r.reason = None;
            }),
            Err(error) => {
                // A signal leaves starting resumable. A definitive readiness
                // failure or elapsed deadline needs a separate bounded stop.
                if record.sandbox_id.is_some() && bridge::signal_exit(&error).is_none() {
                    let _ = self.stop().await;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn stop(&self) -> Result<()> {
        let mut record = {
            let meta = self
                .store
                .metadata(false)?
                .ok_or_else(|| refused("untracked"))?;
            if meta.receipt(&self.id)?.is_some() {
                return Ok(());
            }
            let current = meta.get(&self.id)?.ok_or_else(|| refused("untracked"))?;
            self.check_authority(&current)?;
            if current.phase == Phase::Checking {
                // CAS of Checking -> Creating can no longer succeed.
                return meta.retire(&current, "not_started", Stamp::now()?.unix_ms);
            }
            let mut next = current.clone();
            if !stopping(&current) {
                next.previous_phase = Some(current.phase);
                next.phase = Phase::Stopping;
                meta.commit(&current, &mut next)?;
            }
            next
        };
        let result = self.finish_stop(&mut record).await;
        if let Err(error) = &result {
            if self.metadata()?.receipt(&self.id)?.is_some() {
                return Ok(());
            }
            let _ = self.change(&mut record, |r| {
                r.phase = Phase::CleanupPending;
                r.reason = Some(category(error).into());
            });
        }
        result
    }

    async fn finish_stop(&self, record: &mut Record) -> Result<()> {
        self.recover_id(record).await?;
        let id = record
            .sandbox_id
            .as_deref()
            .ok_or_else(|| refused("state_missing"))?;
        let state = self.client(record)?.terminate(id).await?;
        if state.state != "terminated" {
            return Err(refused("termination_unconfirmed"));
        }
        self.retire(
            record,
            state.termination_reason.as_deref().unwrap_or("unknown"),
        )
    }

    pub(super) async fn rejoin(&self, record: &mut Record) -> Result<()> {
        let state = self.observe(record, true).await?;
        self.verify_ready(record, &state)?;
        if state.process_status == "running" {
            return Err(refused("busy"));
        }
        if record
            .command
            .as_ref()
            .and_then(|c| c.process_id.as_ref())
            .is_none()
        {
            return Err(refused("dispatch_unknown"));
        }
        // Never free a slot on a missing process, timer, or unknown outcome.
        // A detached process result cannot confirm delivery of its streams.
        let exit_code = state.exit_code.ok_or_else(|| refused("command_unknown"))?;
        self.change(record, |r| {
            let command = r.command.as_mut().unwrap();
            command.exit_code = Some(exit_code);
            if command.delivery == Delivery::Pending {
                command.delivery = Delivery::Unknown;
            }
            r.phase = Phase::Ready;
            r.reason = None;
        })
    }

    pub(super) async fn command(
        &self,
        record: &mut Record,
        job: bridge::Command<'_>,
        streams: Streams,
        launch: Option<String>,
    ) -> Result<i32> {
        let requested = self.target()?.exec_timeout;
        let generation = record.generation.clone();
        let client = self.bridge(&generation);
        let result = client
            .exec(job, streams, |event| match event {
                Event::Prepared => {
                    let budget = command_budget(record, requested)?;
                    let command = store::Command {
                        operation_id: self.operation_id.clone(),
                        launch: launch.clone(),
                        process_id: None,
                        acknowledged_at: None,
                        started_at: Stamp::now()?,
                        timeout_seconds: budget.as_secs() + STREAM_GUARD,
                        delivery: Delivery::Pending,
                        exit_code: None,
                    };
                    self.change(record, |r| {
                        r.phase = Phase::Executing;
                        r.command = Some(command);
                        r.reason = None;
                    })?;
                    Ok(budget)
                }
                Event::ExecStarted(id) => {
                    let now = Stamp::now()?;
                    self.change(record, |r| {
                        let command = r.command.as_mut().unwrap();
                        command.process_id = Some(id.into());
                        command.acknowledged_at = Some(now);
                    })?;
                    Ok(Duration::ZERO)
                }
                _ => Err(refused("protocol")),
            })
            .await;
        match result {
            Ok(exit) => {
                self.require_current(record)?;
                // An owner reuses its guest only after a clean worker. Keep
                // any other result in Executing, which can only be stopped.
                let failure = match record.owner {
                    Some(_) if exit.exit_code != 0 => Some("worker_failed"),
                    Some(_) if !exit.stdin_eof => Some("input_incomplete"),
                    _ => None,
                };
                self.change(record, |r| {
                    let command = r.command.as_mut().unwrap();
                    command.delivery = if failure.is_some() && !exit.stdin_eof {
                        Delivery::InputIncomplete
                    } else {
                        Delivery::Complete
                    };
                    command.exit_code = Some(exit.exit_code);
                    match failure {
                        Some(reason) => r.reason = Some(reason.into()),
                        None => r.phase = Phase::Ready,
                    }
                })?;
                tracing::debug!(operation = %self.operation_id, stdin_eof = exit.stdin_eof, "Modal guest completed");
                match failure {
                    Some(reason) => Err(refused(reason)),
                    None => Ok(exit.exit_code),
                }
            }
            Err(error) => {
                let reason = category(&error);
                if record.phase == Phase::Executing
                    && record
                        .command
                        .as_ref()
                        .is_some_and(|cmd| cmd.process_id.is_none())
                    && rejected(&error, "exec")
                {
                    self.change(record, |r| {
                        r.command.as_mut().unwrap().delivery = Delivery::Rejected;
                        if r.owner.is_none() {
                            r.phase = Phase::Ready;
                        }
                        r.reason = Some(reason.into());
                    })?;
                    if let Ok(state) = self.observe(record, false).await {
                        self.verify_ready(record, &state)?;
                    }
                } else if record.phase == Phase::Executing {
                    let _ = self.change(record, |r| {
                        let command = r.command.as_mut().unwrap();
                        command.delivery = match reason {
                            "input_incomplete" => Delivery::InputIncomplete,
                            "output_incomplete" => Delivery::OutputIncomplete,
                            _ => Delivery::Unknown,
                        };
                        if let Some(code) = bridge::observed_exit(&error) {
                            command.exit_code = Some(code);
                            if r.owner.is_none() {
                                r.phase = Phase::Ready;
                            }
                        }
                        r.reason = Some(reason.into());
                    });
                } else if reason == "not_ready"
                    && let Ok(state) = self.observe(record, false).await
                {
                    self.verify_ready(record, &state)?;
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_budget_never_borrows_from_teardown_or_stream_guards() {
        let requested = Duration::from_secs(60);
        assert!(guarded_budget(Duration::from_millis(35_999), requested).is_err());
        assert_eq!(
            guarded_budget(Duration::from_secs(36), requested).unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            guarded_budget(Duration::from_secs(95), requested).unwrap(),
            requested
        );
        assert_eq!(
            guarded_budget(Duration::from_secs(500), requested).unwrap(),
            requested
        );
    }
}
