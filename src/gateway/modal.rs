//! Coordinator for build sessions on Modal. The CLI runs each operation in the
//! foreground. The peer service reuses the same durable sessions through `peer`.
//!
//! Successful admission is separate from command delivery. The operation file
//! lock spans provider calls, but the metadata lock never does. Stop bypasses
//! the former and fences any late acknowledgements via the record revision.
mod bridge;
mod lifecycle;
pub(super) mod owner;
#[cfg(feature = "peer")]
pub(super) mod peer;
mod projection;
mod recovery;
pub(super) mod store;

use super::ops::builder::ResourceError;
use super::{GatewayConfig, RuntimeContext, validate_runtime_context, validate_session_id};
use crate::config::{ModalConfig, ModalTarget};
use anyhow::{Context, Result};
use bridge::{Bridge, State, Streams};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use store::{Delivery, Identity, Phase, Record, Stamp, Store};
use tokio_util::sync::CancellationToken;

/// Resolve the real executable once. An atomic upgrade can unlink it
/// while a long-lived listener still needs to guard the original prefix.
pub(super) fn bundle_dir() -> io::Result<Option<&'static Path>> {
    static LOCATION: LazyLock<io::Result<Option<PathBuf>>> = LazyLock::new(|| {
        let exe = std::env::current_exe()?.canonicalize()?;
        Ok(exe
            .parent()
            .filter(|bin| bin.ends_with("bin"))
            .and_then(Path::parent)
            .map(|root| root.join("lib/aw-gateway/modal")))
    });
    match &*LOCATION {
        Ok(path) => Ok(path.as_deref()),
        Err(error) => Err(error.kind().into()),
    }
}

pub(super) enum Action {
    Up {
        vars: BTreeMap<String, String>,
        generated: bool,
    },
    Status,
    Stop,
    Remove,
    Exec {
        launch: Option<String>,
        argv: Vec<String>,
        cwd: String,
        env: BTreeMap<String, String>,
    },
}

#[derive(Debug)]
pub(super) struct Outcome {
    pub(super) status: Value,
    pub(super) exit_code: i32,
    pub(super) diagnostic: Option<String>,
}

struct Session<'a> {
    store: &'a Store,
    controller: &'a ModalConfig,
    target: Option<&'a ModalTarget>,
    id: Identity,
    operation_id: String,
    // The peer service and live owner handle cancellation outside the helper.
    service: Option<CancellationToken>,
}

// Only explicitly categorized errors may enter status, state or diagnostics.
// In particular, neither SDK errors nor serde errors are returned to callers.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Refused {}

fn refused(reason: &'static str) -> anyhow::Error {
    Refused(reason).into()
}

pub(super) fn is_state_version(error: &anyhow::Error) -> bool {
    error.is::<store::StateVersion>()
}

fn invalid_resources(error: anyhow::Error) -> anyhow::Error {
    ResourceError {
        reason: "resource_invalid",
        field: crate::config::resource_error_dimension(&error).into(),
    }
    .into()
}

fn category(error: &anyhow::Error) -> &'static str {
    if let Some(resource) = error.downcast_ref::<ResourceError>() {
        return resource.reason;
    }
    match error.downcast_ref::<Refused>() {
        Some(err) => err.0,
        None if is_state_version(error) => "state_version",
        None if store::is_permissions_error(error) => "state_permissions",
        None => bridge::category(error),
    }
}

fn stopping(record: &Record) -> bool {
    matches!(record.phase, Phase::Stopping | Phase::CleanupPending)
}

impl<'a> Session<'a> {
    fn new(cfg: &'a GatewayConfig, store: &'a Store, id: Identity) -> Result<Self> {
        Ok(Self {
            controller: cfg
                .modal
                .as_ref()
                .ok_or_else(|| refused("missing_controller"))?,
            target: cfg.modal_targets().get(&id.target),
            store,
            id,
            operation_id: crate::random::random_hex(16)?,
            service: None,
        })
    }

    fn target(&self) -> Result<&ModalTarget> {
        self.target.ok_or_else(|| refused("removed_target"))
    }

    fn client<'b>(&'b self, record: &'b Record) -> Result<Bridge<'b>> {
        self.check_authority(record)?;
        Ok(self.bridge(&record.generation))
    }

    fn bridge<'b>(&'b self, generation: &'b str) -> Bridge<'b> {
        Bridge::new(self.controller, generation, &self.operation_id)
            .for_service(self.service.as_ref())
    }

    fn cancelled(&self) -> bool {
        self.service
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    fn check_authority(&self, record: &Record) -> Result<()> {
        if !record.authority_matches(self.controller) {
            return Err(refused("authority_changed"));
        }
        Ok(())
    }

    // An abandoned preflight is a fresh admission. Only issued sessions
    // are tied to the non-resource creation contract.
    fn contract_failure(&self, record: &Record) -> Option<&'static str> {
        match self.target {
            None => Some("removed_target"),
            Some(target)
                if record.phase != Phase::Checking && !record.matches(self.controller, target) =>
            {
                Some("config_changed")
            }
            _ => None,
        }
    }

    fn metadata(&self) -> Result<store::Metadata<'_>> {
        self.store
            .metadata(false)?
            .ok_or_else(|| refused("state_missing"))
    }

    fn require_current(&self, record: &Record) -> Result<()> {
        let now = self
            .metadata()?
            .get(&self.id)?
            .ok_or_else(|| refused("session_ended"))?;
        if now.generation != record.generation || now.revision != record.revision {
            return Err(refused(if stopping(&now) {
                "stop_requested"
            } else {
                "state_changed"
            }));
        }
        Ok(())
    }

    fn change(&self, record: &mut Record, update: impl FnOnce(&mut Record)) -> Result<()> {
        let mut next = record.clone();
        update(&mut next);
        self.metadata()?.commit(record, &mut next)?;
        *record = next;
        Ok(())
    }

    fn retire(&self, record: &Record, reason: &str) -> Result<()> {
        let meta = self.metadata()?;
        if meta.receipt(&self.id)?.is_some() {
            return Ok(());
        }
        meta.retire(record, reason, Stamp::now()?.unix_ms)
    }

    // A replacement config, a missing record or a lost stop reply is not
    // evidence that the provider stopped this particular sandbox.
    async fn terminate_generation(&self, generation: &str) -> Result<()> {
        use anyhow::ensure;
        let current = || -> Result<(Option<String>, bool)> {
            let meta = self.metadata()?;
            Ok(match meta.receipt(&self.id)? {
                Some(receipt) => (Some(receipt.generation), true),
                None => (meta.get(&self.id)?.map(|r| r.generation), false),
            })
        };
        let (found, ended) = current()?;
        let found = found.context("the session's Modal record is missing")?;
        ensure!(found == generation, refused("ownership"));
        if !ended {
            self.stop().await?;
            ensure!(
                current()? == (Some(found), true),
                refused("termination_unconfirmed")
            );
        }
        Ok(())
    }

    fn diagnostic(&self, reason: &str) -> String {
        let name = &self.id.target;
        let id = &self.id.session_id;
        let hint = match reason {
            "helper_missing" => "install the Modal package with bin/aw-gateway and lib/aw-gateway/modal together, or set [modal].helper to the standalone executable".into(),
            "helper_untrusted" => "check the Modal helper path, ownership, permissions and parent directories".into(),
            "state_version" | "helper_version" => {
                "restore the matching Gateway, helper and configuration bundle".into()
            }
            "invalid_target_variable" | "resource_invalid" =>
                "check the target's available choices with aw-gateway targets --json".into(),
            "resource_conflict" =>
                "inspect the session, omit conflicting assertions or choose a new ID. See aw-gateway targets --json".into(),
            "config_changed" =>
                "creation settings changed. Restore the prior settings to copy files out, then stop this VM and use a new session ID".into(),
            "owner_session" =>
                "use the owner controller for this target. To discard an abandoned VM, use stop or reconcile".into(),
            "owner_lost" =>
                format!("finish cleanup with aw-gateway stop {name} --session-id {id} or reconcile"),
            "session_collision" => "choose a new session ID".into(),
            "untracked" | "session_ended" if self.target.is_some_and(|t| t.owner_profiles.is_some()) =>
                "start the owner controller with a new session ID".into(),
            "untracked" | "session_ended" => format!(
                "start a new session with aw-gateway up {name} --json and upload sources again"
            ),
            "dispatch_unknown" | "command_unknown" | "insufficient_time" => {
                format!("stop this VM with aw-gateway stop {name} --session-id {id}")
            }
            _ => format!("inspect with aw-gateway status {name} --session-id {id} --json"),
        };
        format!(
            "Modal {name} session {id}: {reason}. {hint}. Keep the same config path and context"
        )
    }

    fn failed(&self, error: &anyhow::Error) -> Outcome {
        let reason = category(error);
        let mut status = if reason == "session_collision" {
            projection::unknown(&self.id, reason)
        } else {
            self.local_status(Some(reason))
                .unwrap_or_else(|_| projection::unknown(&self.id, reason))
        };
        let mut diagnostic = self.diagnostic(reason);
        if let Some(resource) = error.downcast_ref::<ResourceError>() {
            diagnostic.push_str(&format!(". Target field {}", resource.field));
        }
        if status["phase"] == "executing" {
            let estimate = status["command_deadline_utc"].as_str().unwrap_or("unknown");
            diagnostic.push_str(&format!(
                ". Compute may continue (estimated deadline {estimate}). To discard the workspace: aw-gateway stop {} --session-id {}",
                self.id.target, self.id.session_id));
        }
        status["reason"] = reason.into();
        Outcome {
            status,
            exit_code: bridge::signal_exit(error).unwrap_or(1),
            diagnostic: Some(diagnostic),
        }
    }

    async fn apply(&self, action: Action, streams: Streams) -> Result<Outcome> {
        if matches!(action, Action::Status) {
            return self.status().await;
        }
        let code = if matches!(action, Action::Stop | Action::Remove) {
            self.stop().await?;
            0
        } else {
            self.foreground(action, streams).await?
        };
        let status = self.local_status(None)?;
        Ok(Outcome {
            status,
            exit_code: code,
            diagnostic: None,
        })
    }
}

pub(super) async fn execute(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: &str,
    session_id: &str,
    action: Action,
) -> Result<Outcome> {
    execute_with_streams(cfg, context, target, session_id, action, Streams::stdio()).await
}

pub(super) async fn copy(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: &str,
    session_id: &str,
    argv: Vec<String>,
    transfer: super::copy::Transfer,
) -> Result<i32> {
    let action = Action::Exec {
        launch: None,
        argv,
        cwd: "/".to_string(),
        env: BTreeMap::new(),
    };
    let streams = Streams {
        stdin: Some(transfer.stdin),
        stdout: Some(transfer.stdout),
        stderr: Some(transfer.stderr),
        cancel: transfer.completion.cancel.clone(),
        sender_failed: Some(transfer.completion.sender_failed.clone()),
    };
    let result = execute_with_streams(cfg, context, target, session_id, action, streams)
        .await
        .map(|outcome| {
            if let Some(message) = outcome.diagnostic {
                eprintln!("aw-gateway: {message}");
            }
            outcome.exit_code
        });
    transfer.completion.finish(result).await
}

async fn execute_with_streams(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: &str,
    session_id: &str,
    action: Action,
    streams: Streams,
) -> Result<Outcome> {
    validate_runtime_context(&cfg.context_vars, context)?;
    validate_session_id(session_id)?;
    anyhow::ensure!(
        cfg.modal_targets().contains_key(target),
        "unknown Modal target"
    );
    if let Action::Exec { argv, cwd, env, .. } = &action {
        crate::config::validate_modal_command(argv, Some(cwd), env)?;
    }
    let store = Store::new(cfg).context("open Modal state")?;
    let session = Session::new(cfg, &store, store.identity(target, session_id, context)?)?;
    let start = Instant::now();
    let result = async {
        if matches!(action, Action::Up { .. } | Action::Exec { .. }) {
            store::check_config(cfg).map_err(|_| refused("mount_overlap"))?;
        }
        session.apply(action, streams).await
    }
    .await;
    let outcome = match result {
        Ok(result) => result,
        Err(error) => session.failed(&error),
    };
    tracing::debug!(
        operation = %session.operation_id, target_name = target,
        phase = %outcome.status["phase"], elapsed_ms = start.elapsed().as_millis() as u64,
        result = outcome.exit_code, reason = %outcome.status["reason"],
        cleanup_pending = %outcome.status["cleanup_pending"], "Modal operation finished"
    );
    Ok(outcome)
}

pub(super) use recovery::{reconcile, status_all};

// Editing a configuration must not hide existing cleanup obligations. Defer
// any IO error to the real inventory read, which reports a partial result.
pub(super) fn has_inventory(cfg: &GatewayConfig) -> bool {
    Store::new(cfg)
        .and_then(|store| store.has_scope())
        .unwrap_or(true)
}

pub(super) fn unavailable(target: &str, id: &str, error: &anyhow::Error) -> Outcome {
    let mut status = projection::initial(target, id);
    for field in ["status", "phase", "command_state", "delivery"] {
        status[field] = "unknown".into();
    }
    let (reason, hint) = if is_state_version(error) {
        (
            "state_version",
            ". Restore the matching Gateway, helper and configuration bundle",
        )
    } else {
        ("controller_error", "")
    };
    status["reason"] = reason.into();
    Outcome {
        status,
        exit_code: 1,
        diagnostic: Some(format!("Modal {target} session {id}: {reason}{hint}")),
    }
}
