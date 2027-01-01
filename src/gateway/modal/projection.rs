//! Public state is intentionally disjoint from the provider journal. A
//! read-only poll can report a detached exit without committing delivery.
use super::{
    Delivery, Identity, Outcome, Phase, Record, Result, Session, State, refused, stopping, store,
};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn base(id: &Identity) -> Value {
    initial(&id.target, &id.session_id)
}
pub(super) fn initial(target: &str, session_id: &str) -> Value {
    json!({
        "kind": "modal", "target": target, "session_id": session_id, "mode": "ephemeral",
        "status":"untracked", "phase":"untracked", "busy":false,
        "next_action":"inspect", "reason":null, "launch":null, "cleanup_pending":false,
        "command_state":"none", "command_operation_id":null, "command_exit_code":null,
        "command_deadline_utc":null, "delivery":"none", "termination_reason":null,
        "max_lifetime_seconds":null, "idle_timeout_seconds":null,
        "resources":null, "target_vars":null,
    })
}

pub(super) fn unknown(id: &Identity, reason: &str) -> Value {
    let mut value = base(id);
    value["status"] = "unknown".into();
    value["phase"] = "unknown".into();
    value["reason"] = reason.into();
    value
}

fn terminal(done: &store::Receipt) -> Value {
    let mut value = base(&done.identity);
    value["status"] = "terminated".into();
    value["phase"] = "retired".into();
    value["next_action"] = "new_session".into();
    value["termination_reason"] = done.reason.clone().into();
    value["max_lifetime_seconds"] = done.max_lifetime_seconds.into();
    value["idle_timeout_seconds"] = done.idle_timeout_seconds.into();
    value
}

fn deadline(command: &store::Command) -> Option<String> {
    let started = command
        .acknowledged_at
        .as_ref()
        .unwrap_or(&command.started_at);
    let ms = started
        .unix_ms
        .checked_add(command.timeout_seconds.checked_mul(1000)?)?;
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

/// An owner's guest needs cleanup as soon as its owner is gone.
pub(super) fn cleanup_pending(record: &Record, locked: bool) -> bool {
    stopping(record) || (record.owner.is_some() && !locked)
}

fn active(record: &Record, observed: Option<&State>, locked: bool, failure: Option<&str>) -> Value {
    let mut value = base(&record.identity);
    let status = observed.map_or_else(
        || {
            if failure.is_none() && record.phase == Phase::Ready {
                "ready"
            } else {
                "unknown"
            }
        },
        |s| s.state.as_str(),
    );
    let command = record.command.as_ref();
    let poll = observed.map_or("none", |s| s.process_status.as_str());
    let exit = observed
        .and_then(|s| s.exit_code)
        .or_else(|| command.and_then(|c| c.exit_code));
    let dispatch_unknown = !locked
        && record.phase == Phase::Executing
        && command.is_some_and(|c| c.process_id.is_none());
    let command_state = if command.is_none() {
        "none"
    } else if command.is_some_and(|c| c.delivery == Delivery::Rejected) {
        "rejected"
    } else if exit.is_some() {
        "exited"
    } else if dispatch_unknown {
        "dispatch_unknown"
    } else if poll == "running" || (locked && poll == "none") {
        "running"
    } else {
        "unknown"
    };
    let pending = record.phase == Phase::Executing && exit.is_none() && command_state != "rejected";
    let can_retry = matches!(failure, None | Some("busy") | Some("startup_incomplete"))
        || (record.phase == Phase::Creating
            && record.reason.is_none()
            && !matches!(
                failure,
                Some(
                    "invalid_target_variable"
                        | "resource_invalid"
                        | "resource_conflict"
                        | "ownership"
                        | "authority_changed"
                        | "state_version"
                        | "helper_version"
                        | "helper_missing"
                        | "helper_untrusted"
                        | "config_changed"
                        | "removed_target"
                        | "state_changed"
                )
            ));
    let next = if status == "terminated" {
        "new_session"
    } else if stopping(record) {
        if locked || record.phase == Phase::Stopping {
            "stop"
        } else {
            "reconcile"
        }
    } else if record.owner.is_some() {
        // No other caller may use this guest, and nothing can resume it.
        if locked { "wait" } else { "stop" }
    } else if dispatch_unknown
        || matches!(poll, "missing" | "unknown")
        || matches!(failure, Some("insufficient_time" | "command_unknown"))
    {
        "stop"
    } else if !can_retry {
        "inspect"
    } else if locked || poll == "running" {
        "wait"
    } else if record.phase == Phase::Creating && record.reason.is_some() {
        "inspect"
    } else if matches!(
        record.phase,
        Phase::Checking | Phase::Creating | Phase::Starting
    ) {
        "up"
    } else if pending {
        "stop"
    } else if status == "ready" {
        "run"
    } else {
        "inspect"
    };
    value["status"] = status.into();
    value["phase"] = json!(record.phase);
    value["busy"] = (status != "terminated" && (locked || pending)).into();
    value["next_action"] = next.into();
    value["reason"] = json!(failure.or(record.reason.as_deref()));
    value["launch"] = json!(
        command
            .and_then(|c| c.launch.as_deref())
            .filter(|_| pending)
    );
    value["cleanup_pending"] = cleanup_pending(record, locked).into();
    value["max_lifetime_seconds"] = record.max_lifetime_seconds.into();
    value["idle_timeout_seconds"] = record.idle_timeout_seconds.into();
    value["resources"] = record.resources.public();
    value["target_vars"] = json!(record.selection().values());
    value["termination_reason"] = json!(observed.and_then(|s| s.termination_reason.as_deref()));
    if let Some(command) = command {
        value["command_state"] = command_state.into();
        value["command_operation_id"] = command.operation_id.clone().into();
        value["command_deadline_utc"] = json!(deadline(command));
        value["command_exit_code"] = json!(exit);
        let delivery = if !locked && command.delivery == Delivery::Pending {
            Delivery::Unknown
        } else {
            command.delivery
        };
        value["delivery"] = json!(delivery);
    }
    value
}

impl Session<'_> {
    pub(super) fn local_status(&self, failure: Option<&str>) -> Result<Value> {
        self.local_status_for(failure, None)
    }

    pub(super) fn local_status_for(
        &self,
        failure: Option<&str>,
        generation: Option<&str>,
    ) -> Result<Value> {
        if let Some(meta) = self.store.metadata(false)? {
            if let Some(done) = meta.receipt(&self.id)? {
                let mut value = terminal(&done);
                value["reason"] = json!(failure);
                return Ok(value);
            }
            if let Some(record) = meta.get(&self.id)? {
                self.check_authority(&record)?;
                // The scan and poll do not hold the metadata lock. A valid
                // replacement has its own plan and did not fail this poll.
                let failure = if generation.is_some_and(|expected| expected != record.generation) {
                    Some("state_changed")
                } else {
                    failure
                };
                return Ok(active(&record, None, meta.busy(&self.id)?, failure));
            }
        }
        if generation.is_some() {
            return Err(refused("state_missing"));
        }
        Ok(base(&self.id))
    }

    pub(super) async fn observe(&self, record: &Record, poll: bool) -> Result<State> {
        let process_id = record
            .command
            .as_ref()
            .and_then(|c| c.process_id.as_deref())
            .filter(|_| poll);
        let client = self.client(record)?;
        match &record.sandbox_id {
            Some(id) => client.inspect(id, process_id).await,
            None => client.recover().await,
        }
    }

    pub(super) async fn status(&self) -> Result<Outcome> {
        let (record, locked) = {
            let meta = self
                .store
                .metadata(false)?
                .ok_or_else(|| refused("untracked"))?;
            if let Some(done) = meta.receipt(&self.id)? {
                return Ok(Outcome {
                    status: terminal(&done),
                    diagnostic: None,
                    exit_code: 0,
                });
            }
            (
                meta.get(&self.id)?.ok_or_else(|| refused("untracked"))?,
                meta.busy(&self.id)?,
            )
        };
        self.check_authority(&record)?;
        let drift = self.contract_failure(&record);
        let lookup = record.phase == Phase::Creating && drift.is_some();
        let observation = if record.sandbox_id.is_none() && !lookup {
            None
        } else {
            Some(
                self.observe(&record, record.phase == Phase::Executing && !locked)
                    .await?,
            )
        };
        self.require_current(&record)?;
        let failure = if observation
            .as_ref()
            .is_some_and(|s| s.state == "terminated")
        {
            None
        } else if record.owner.is_some() {
            // A live owner keeps the settings it started with.
            (!locked && !stopping(&record)).then_some("owner_lost")
        } else if drift.is_some() && !stopping(&record) {
            drift
        } else if !locked && record.phase == Phase::Creating && record.reason.is_some() {
            Some("creation_unknown")
        } else if observation
            .as_ref()
            .is_some_and(|s| matches!(s.process_status.as_str(), "missing" | "unknown"))
        {
            Some("command_unknown")
        } else {
            None
        };
        Ok(Outcome {
            status: active(&record, observation.as_ref(), locked, failure),
            diagnostic: failure.map(|reason| self.diagnostic(reason)),
            exit_code: i32::from(failure.is_some()),
        })
    }
}
