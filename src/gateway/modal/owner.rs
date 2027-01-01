//! Hold a single Modal operation lock across a series of required workers.
//! The live controller is the only caller that can issue a new process.
//! Losing it always leads to termination, including during provisioning.
mod pipe;

use super::{
    GatewayConfig, Record, RuntimeContext, Session, Store, category, refused, store,
    validate_runtime_context, validate_session_id,
};
use crate::gateway::{
    execution::ForegroundSignalListener,
    ops::builder::select_resources,
    owner::{Controller, read_request},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use tokio::{
    net::UnixListener,
    time::{Duration, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

pub(in crate::gateway) async fn run(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: &str,
    id: &str,
) -> Result<()> {
    validate_runtime_context(&cfg.context_vars, context)?;
    validate_session_id(id)?;
    let store = Store::new(cfg)?;
    let mut session = Session::new(cfg, &store, store.identity(target, id, context)?)?;
    let target = session.target()?;
    ensure!(
        target.owner_profiles.is_some(),
        "target requires owner_profiles"
    );
    store::check_config(cfg)?;
    let selected = select_resources(target, &BTreeMap::new())?;
    let mut signals = ForegroundSignalListener::new()?;
    let input = Controller::new()?;
    let dir = tempfile::Builder::new().prefix("aw-owner-").tempdir()?;
    crate::fileutil::set_mode(dir.path(), 0o700)?;
    let endpoint = dir.path().join("owner.sock");
    let listener = UnixListener::bind(&endpoint).context("bind Modal owner socket")?;
    crate::fileutil::set_mode(&endpoint, 0o600)?;

    let operation = store
        .try_operation(&session.id, true)?
        .ok_or_else(|| refused("busy"))?;
    let cancel = CancellationToken::new();
    session.service = Some(cancel.clone());
    let mut record = session.reserve(&operation, None, &selected).await?;
    let result = {
        let live = session.serve(&mut record, listener, &cancel);
        tokio::pin!(live);
        tokio::select! {
            result = &mut live => result,
            caller = input.handback() => {
                cancel.cancel();
                let settled = live.await;
                caller.map_err(|_| refused("controller_lost")).and(settled)
            }
            _ = signals.recv() => {
                cancel.cancel();
                let _ = live.await;
                Err(refused("interrupted"))
            }
        }
    };

    // The provider may still be billing even after a local stream error.
    // Do not signal a clean handback without the matching durable receipt.
    session.service = Some(CancellationToken::new());
    if let Err(error) = session.terminate_generation(&record.generation).await {
        anyhow::bail!(
            "Modal owner cleanup pending ({}). Run stop or reconcile with the same configuration and session ID",
            category(&error)
        );
    }
    result.map_err(|e| anyhow::anyhow!("Modal owner ended ({})", category(&e)))
}

impl Session<'_> {
    async fn serve(
        &mut self,
        record: &mut Record,
        listener: UnixListener,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.provision(record).await?;
        self.require_current(record)?;
        ensure!(!cancel.is_cancelled(), refused("interrupted"));
        let owner = record.owner.clone().context("missing owner identity")?;
        let target = self.target.ok_or_else(|| refused("removed_target"))?;
        let profiles = target.owner_profiles.as_ref().context("missing profiles")?;
        let hello = json!({
            "version":1, "backend":"modal", "endpoint":listener.local_addr()?.as_pathname(),
            "instance":owner, "pty_slots":0, "profiles":target.owner_profile_digests(),
            "expires_unix_ms":record.expires_unix_ms,
            "exec_timeout_seconds":target.exec_timeout.as_secs(),
            "idle_timeout_seconds":record.idle_timeout_seconds,
        });
        let uid = crate::paths::UserContext::current()?.uid;
        writeln!(std::io::stdout().lock(), "{hello}")?;
        let mut idle = std::pin::pin!(sleep(target.idle_timeout));
        let mut poll = tokio::time::interval(Duration::from_secs(2));
        loop {
            let (mut client, _) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                _ = &mut idle => return Err(refused("idle_timeout")),
                _ = poll.tick() => {
                    self.require_current(record)?;
                    ensure!(record.created_at.elapsed().is_some_and(|elapsed| elapsed < target.max_lifetime),
                        refused("lifetime_expired"));
                    continue;
                }
                result = listener.accept() => result?,
            };
            if client.peer_cred()?.uid() != uid {
                continue;
            }
            let request = timeout(
                Duration::from_secs(5),
                read_request(&mut client, &owner, profiles, ""),
            );
            let params = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                result = request => {
                    let Ok(Ok(request)) = result else { continue };
                    request
                },
            };
            self.require_current(record)?;
            let worker = pipe::run(
                self,
                record,
                &profiles[&params.profile],
                client,
                &owner,
                cancel,
            );
            tokio::pin!(worker);
            loop {
                tokio::select! {
                    biased;
                    result = &mut worker => { result?; break; },
                    // Never queue a competing open behind a long-running worker.
                    client = listener.accept() => {
                        if let Err(e) = client {
                            cancel.cancel();
                            let _ = worker.await;
                            return Err(e.into());
                        }
                    },
                }
            }
            idle.as_mut()
                .reset(tokio::time::Instant::now() + target.idle_timeout);
        }
    }
}
