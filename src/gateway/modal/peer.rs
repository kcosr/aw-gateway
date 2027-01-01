//! Modal sandboxes for peer sessions. Each session owns one private Modal
//! session, and the peer journal saves its generation before the provider can
//! act. `retire` needs the Modal record or receipt for that same generation.
//! A missing one proves nothing, so the session keeps its slot.
use super::store::{self, Delivery, Operation, Phase, Record, Stamp, Store, digest};
use super::{Session, bridge, category, refused};
use crate::config::{GatewayConfig, validate_modal_command};
use crate::context::{RuntimeContext, validate_runtime_context};
use crate::gateway::ops::builder::select_resources;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub(in crate::gateway) use bridge::Streams;

#[cfg(test)]
mod tests;

/// Everything needed to find one session's sandbox again.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway) struct Pin {
    /// The user and root config path that select the Modal state directory.
    scope: String,
    target: String,
    /// Names the Modal session. Callers never see it.
    session: String,
    /// Empty until a sandbox may be created. An omitted field is an error.
    #[serde(deserialize_with = "Option::deserialize")]
    generation: Option<String>,
}

/// A ready sandbox. Its operation lock keeps other Gateway processes from
/// running commands here. They can still stop it.
pub(in crate::gateway) struct Guest {
    cfg: GatewayConfig,
    store: Store,
    pin: Pin,
    _operation: Operation,
}

/// A command without a confirmed exit and complete streams.
#[derive(Debug)]
pub(in crate::gateway) struct Unsettled {
    /// False only when the provider cannot have run the command.
    pub(in crate::gateway) started: bool,
    reason: &'static str,
}

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = if self.started {
            "outcome is unknown"
        } else {
            "did not start"
        };
        write!(f, "Modal command {outcome} ({})", self.reason)
    }
}
impl std::error::Error for Unsettled {}

/// Choose the identity of a new session. This touches neither the Modal state
/// directory nor the provider.
pub(in crate::gateway) fn pin(cfg: &GatewayConfig, target: &str, instance: &str) -> Result<Pin> {
    let store = Store::new(cfg)?;
    // The caller knows the instance. The random part keeps this name private.
    let secret = crate::random::random_hex(16)?;
    let key = digest(b"peer-session", &[instance.as_bytes(), secret.as_bytes()]);
    let pin = Pin {
        scope: store.key(),
        target: target.into(),
        session: format!("peer-{}", &key[..32]),
        generation: None,
    };
    pin.identity(&store)?;
    Ok(pin)
}

impl Pin {
    fn identity(&self, store: &Store) -> Result<store::Identity> {
        store.identity(&self.target, &self.session, &RuntimeContext::empty())
    }

    fn check_scope(&self, store: &Store) -> Result<()> {
        ensure!(
            self.scope == store.key(),
            "the session's Modal state belongs to another root config path or user"
        );
        Ok(())
    }

    fn nonce(&self, operation: &str) -> String {
        let generation = self.generation.as_deref().unwrap_or_default();
        let parts = [generation, &self.session, operation].map(str::as_bytes);
        digest(b"peer-operation", &parts)[..32].to_owned()
    }
}

impl<'a> Session<'a> {
    fn service(
        cfg: &'a GatewayConfig,
        store: &'a Store,
        pin: &Pin,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let mut session = Self::new(cfg, store, pin.identity(store)?)?;
        session.service = Some(cancel);
        Ok(session)
    }
}

/// Start one sandbox. `save` receives the generation before the provider can
/// act on it, and an error from it prevents the start. After any error the
/// caller still has to `retire` the last saved pin.
///
/// Cancelling stops the sandbox. A create request already in flight gets a few
/// seconds to report its ID first.
pub(in crate::gateway) async fn create(
    cfg: &GatewayConfig,
    pin: &Pin,
    cancel: CancellationToken,
    save: impl FnMut(&Pin) -> Result<()> + Send,
) -> Result<Guest> {
    create_in(Store::new(cfg)?, cfg, pin, cancel, save).await
}

async fn create_in(
    store: Store,
    cfg: &GatewayConfig,
    pin: &Pin,
    cancel: CancellationToken,
    mut save: impl FnMut(&Pin) -> Result<()> + Send,
) -> Result<Guest> {
    pin.check_scope(&store)?;
    ensure!(pin.generation.is_none(), "peer session was already started");
    validate_runtime_context(&cfg.context_vars, &RuntimeContext::empty())?;
    store::check_config(cfg).map_err(|_| refused("mount_overlap"))?;
    let session = Session::service(cfg, &store, pin, cancel)?;
    let selected = select_resources(session.target()?, &BTreeMap::new())?;
    let operation = store
        .try_operation(&session.id, true)?
        .ok_or_else(|| refused("busy"))?;
    let mut record = session.reserve(&operation, None, &selected).await?;
    let mut pin = pin.clone();
    pin.generation = Some(record.generation.clone());
    if let Err(error) = save(&pin) {
        let _ = session.retire(&record, "not_started");
        return Err(error);
    }
    session.provision(&mut record).await?;
    drop(session);
    Ok(Guest {
        cfg: cfg.clone(),
        store,
        pin,
        _operation: operation,
    })
}

impl Guest {
    /// Run one command and return its confirmed exit code. Every other result
    /// is an `Unsettled` error. Nothing is retried, and a command that may
    /// have started can keep running until `retire`.
    pub(in crate::gateway) async fn exec(
        &self,
        operation: &str,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        streams: Streams,
    ) -> Result<i32> {
        let refuse = |error: anyhow::Error| Unsettled {
            started: false,
            reason: category(&error),
        };
        let (session, mut record, cwd) = self
            .prepare(operation, &argv, cwd, &streams)
            .map_err(refuse)?;
        let sandbox_id = record.sandbox_id.clone().unwrap_or_default();
        let job = bridge::Command {
            sandbox_id: &sandbox_id,
            argv: &argv,
            cwd: &cwd,
            env: &BTreeMap::new(),
        };
        let result = session.command(&mut record, job, streams, None).await;
        result.map_err(|error| {
            // The record names this operation from just before authorization.
            let started = record.command.as_ref().is_some_and(|command| {
                command.operation_id == session.operation_id
                    && command.delivery != Delivery::Rejected
            });
            Unsettled {
                started,
                reason: category(&error),
            }
            .into()
        })
    }

    fn prepare(
        &self,
        operation: &str,
        argv: &[String],
        cwd: Option<PathBuf>,
        streams: &Streams,
    ) -> Result<(Session<'_>, Record, String)> {
        // A missing stream would fall back to the service's own descriptors.
        if streams.stdin.is_none() || streams.stdout.is_none() || streams.stderr.is_none() {
            return Err(refused("missing_stream"));
        }
        let cancel = streams.cancel.clone();
        let mut session = Session::service(&self.cfg, &self.store, &self.pin, cancel)?;
        session.operation_id = self.pin.nonce(operation);
        let cwd = match cwd {
            Some(cwd) => cwd
                .into_os_string()
                .into_string()
                .map_err(|_| refused("invalid_command"))?,
            None => session.target()?.workdir.clone(),
        };
        validate_modal_command(argv, Some(&cwd), &BTreeMap::new())
            .map_err(|_| refused("invalid_command"))?;
        let record = session
            .metadata()?
            .get(&session.id)?
            .ok_or_else(|| refused("session_ended"))?;
        if Some(&record.generation) != self.pin.generation.as_ref() {
            return Err(refused("ownership"));
        }
        // Never rejoin. An unfinished command means this session is over.
        if record.phase != Phase::Ready {
            return Err(refused("not_ready"));
        }
        if let Some(reason) = session.contract_failure(&record) {
            return Err(refused(reason));
        }
        Ok((session, record, cwd))
    }
}

/// Stop the sandbox and confirm that it ended. An error leaves the session's
/// slot taken, and the caller tries again later.
pub(in crate::gateway) async fn retire(cfg: &GatewayConfig, pin: &Pin) -> Result<()> {
    retire_in(&Store::new(cfg)?, cfg, pin).await
}

async fn retire_in(store: &Store, cfg: &GatewayConfig, pin: &Pin) -> Result<()> {
    let Some(generation) = &pin.generation else {
        // No sandbox can exist, because creation saves its generation first.
        // Only an unused reservation in this state directory can remain.
        if pin.scope == store.key()
            && let Some(meta) = store.metadata(false)?
            && let Some(record) = meta.get(&pin.identity(store)?)?
        {
            ensure!(record.phase == Phase::Checking, refused("ownership"));
            meta.retire(&record, "not_started", Stamp::now()?.unix_ms)?;
        }
        return Ok(());
    };
    pin.check_scope(store)?;
    let session = Session::service(cfg, store, pin, CancellationToken::new())?;
    let current = || -> Result<(Option<String>, bool)> {
        let meta = session.metadata()?;
        Ok(match meta.receipt(&session.id)? {
            Some(receipt) => (Some(receipt.generation), true),
            None => (meta.get(&session.id)?.map(|r| r.generation), false),
        })
    };
    let (found, ended) = current()?;
    let found = found.context("the session's Modal record is missing")?;
    ensure!(&found == generation, refused("ownership"));
    if !ended {
        session.stop().await?;
        ensure!(
            current()? == (Some(found), true),
            refused("termination_unconfirmed")
        );
    }
    Ok(())
}
