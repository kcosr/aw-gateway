//! Reconcile only the controller's own inventory. No provider-wide search.
use super::{
    GatewayConfig, Phase, Record, Result, RuntimeContext, Session, Store, category, refused,
    stopping, store, validate_runtime_context,
};
use crate::config::ResourceSelection;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

fn inventory(store: &Store) -> Result<Vec<Record>> {
    store
        .metadata(false)?
        .map(|meta| meta.inventory())
        .unwrap_or_else(|| Ok(Vec::new()))
}

impl Session<'_> {
    pub(super) async fn reserve(
        &self,
        operation: &store::Operation,
        previous: Option<&Record>,
        selected: &ResourceSelection,
    ) -> Result<Record> {
        selected.validate().map_err(super::invalid_resources)?;
        let target = self.target()?;
        let limit = target.max_sandboxes;
        let reserve = |meta: &store::Metadata<'_>| {
            if meta.receipt(&self.id)?.is_some() {
                return Err(refused("session_ended"));
            }
            let record = Record::new(self.id.clone(), self.controller, target, selected)?;
            if let Some(old) = previous {
                meta.replace_checking(operation, old, &record, limit)?;
            } else {
                meta.reserve(&record, limit)?;
            }
            Ok(record)
        };
        let mut candidates = {
            let meta = self.metadata()?;
            let records = meta
                .inventory()?
                .into_iter()
                .filter(|r| r.identity.target == self.id.target && r.identity != self.id)
                .collect::<Vec<_>>();
            if records.len() < limit {
                return reserve(&meta);
            }
            records
        };
        // The quota is controller-wide. Never stop or disclose another
        // context's session. Only reclaim provider-confirmed terminal slots.
        // Rotate a bounded sweep so a full set of long-running sessions
        // cannot permanently hide a later expired reservation.
        if candidates.len() > 8 {
            let offset = usize::from_str_radix(&self.operation_id[..8], 16)? % candidates.len();
            candidates.rotate_left(offset);
        }
        let mut probes = 0;
        for r in candidates {
            if !r.authority_matches(self.controller) {
                continue;
            }
            let Some(_guard) = self.store.try_operation(&r.identity, false)? else {
                continue;
            };
            if self.metadata()?.get(&r.identity)?.as_ref() != Some(&r) {
                continue;
            }
            if r.phase == Phase::Checking {
                self.metadata()?.discard(&r)?;
                break;
            }
            if r.sandbox_id.is_none() {
                continue;
            }
            probes += 1;
            match self.observe(&r, false).await {
                Ok(state) if state.state == "terminated" => {
                    let meta = self.metadata()?;
                    if meta.get(&r.identity)?.as_ref() == Some(&r) {
                        meta.retire(
                            &r,
                            state.termination_reason.as_deref().unwrap_or("unknown"),
                            super::Stamp::now()?.unix_ms,
                        )?;
                        break;
                    }
                }
                Err(e) if super::bridge::signal_exit(&e).is_some() || self.cancelled() => {
                    return Err(e);
                }
                _ => {}
            }
            if probes >= 8 {
                break;
            }
        }
        reserve(&self.metadata()?)
    }

    pub(super) async fn reconcile_one(
        &self,
        mut record: Record,
        receipt: Option<store::Receipt>,
        dry: bool,
    ) -> Result<&'static str> {
        let Some(guard) = self.store.try_operation(&self.id, false)? else {
            return Ok("busy");
        };
        self.check_authority(&record)?;
        if let Some(done) = receipt {
            self.metadata()?
                .finish_retirement(&record, &done, &guard, dry)?;
            return Ok(if dry {
                "would_finish_retirement"
            } else {
                "finished_retirement"
            });
        }
        self.require_current(&record)?;
        if record.owner.is_some() {
            // The free lock proves that the owner is gone. Its guest may hold
            // part of an unfinished job, so stop it in any phase and under any
            // current configuration. Never resume it or rejoin its command.
            if dry {
                return Ok("would_stop");
            }
            self.stop().await?;
            return Ok("stopped");
        }
        if record.phase == Phase::Checking {
            if !dry {
                self.metadata()?.discard(&record)?;
            }
            return Ok("discard_unissued");
        }
        if !dry && stopping(&record) {
            self.stop().await?;
            return Ok("stopped");
        }
        let drift = self.contract_failure(&record);
        // Ineligible startup is read-only on both paths. An observed
        // termination still permits retirement under the original authority.
        if !dry && drift.is_none() && matches!(record.phase, Phase::Creating | Phase::Starting) {
            return match self.start(&mut record).await {
                Ok(()) => Ok("ready"),
                Err(_) if self.metadata()?.receipt(&self.id)?.is_some() => Ok("retired"),
                Err(e) => Err(e),
            };
        }
        if !dry && record.phase == Phase::Executing && self.target.is_some() {
            return match self.rejoin(&mut record).await {
                Ok(()) => Ok("command_exited"),
                Err(e) if category(&e) == "busy" => Ok("busy"),
                Err(e) if category(&e) == "session_ended" => Ok("retired"),
                Err(e) => Err(e),
            };
        }
        let state = self
            .observe(&record, record.phase == Phase::Executing)
            .await?;
        self.require_current(&record)?;
        if state.state == "terminated" {
            if !dry {
                self.retire(
                    &record,
                    state.termination_reason.as_deref().unwrap_or("unknown"),
                )?;
            }
            return Ok(if dry { "would_retire" } else { "retired" });
        }
        if stopping(&record) {
            return Ok("would_stop");
        }
        if let Some(reason) = drift
            && (matches!(record.phase, Phase::Creating | Phase::Starting) || self.target.is_none())
        {
            return Err(refused(reason));
        }
        match record.phase {
            Phase::Creating | Phase::Starting => Ok("would_resume"),
            Phase::Executing if state.process_status == "running" => Ok("busy"),
            Phase::Executing if state.exit_code.is_some() => Ok("would_record_exit"),
            Phase::Executing => Err(refused("command_unknown")),
            Phase::Ready if state.state == "ready" => Ok("preserved"),
            _ => Err(refused("not_ready")),
        }
    }
}

pub(in crate::gateway) async fn reconcile(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: Option<&str>,
    dry_run: bool,
) -> Result<(Vec<Value>, bool)> {
    if !context.is_empty() {
        validate_runtime_context(&cfg.context_vars, context)?;
    }
    let store = Store::new(cfg)?;
    let mut results = Vec::new();
    let mut success = true;
    let records = match store.metadata(false)? {
        Some(meta) => meta.physical_inventory()?,
        None => return Ok((results, success)),
    };
    for (record, receipt) in records {
        let id = record.identity.clone();
        if target.is_some_and(|name| name != id.target)
            || (!context.is_empty() && context.as_map() != &id.context)
        {
            continue;
        }
        let mut pending = receipt.is_none() && stopping(&record);
        let result = async {
            validate_runtime_context(
                &cfg.context_vars,
                &RuntimeContext::from_map(id.context.clone()),
            )
            .map_err(|_| refused("invalid_context"))?;
            Session::new(cfg, &store, id.clone())?
                .reconcile_one(record, receipt, dry_run)
                .await
        }
        .await;
        let (decision, reason) = match result {
            Ok(decision) => (decision, None),
            Err(e) => {
                success = false;
                // A failed readiness probe can itself initiate cleanup.
                if let Ok(Some(meta)) = store.metadata(false)
                    && let Ok(r) = meta.get(&id)
                {
                    pending = r.is_some_and(|r| {
                        let locked = meta.busy(&id).unwrap_or(true);
                        super::projection::cleanup_pending(&r, locked)
                    });
                }
                ("error", Some(category(&e)))
            }
        };
        pending |= decision == "would_stop";
        results.push(json!({"kind":"modal", "target":id.target,"session_id":id.session_id,
             "decision":decision, "reason":reason,"cleanup_pending":pending && !matches!(decision,"stopped"|"retired")}));
    }
    Ok((results, success))
}

pub(in crate::gateway) async fn status_all(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
) -> Result<(Vec<Value>, bool)> {
    validate_runtime_context(&cfg.context_vars, context)?;
    let store = Store::new(cfg)?;
    let records = inventory(&store)?
        .into_iter()
        .filter(|r| &r.identity.context == context.as_map());
    let mut probes = stream::iter(records)
        .map(|record| {
            let store = &store;
            async move {
                let id = record.identity;
                let session = match Session::new(cfg, store, id.clone()) {
                    Ok(session) => session,
                    Err(e) => return (super::projection::unknown(&id, category(&e)), false),
                };
                match session.status().await {
                    Ok(outcome) => (outcome.status, outcome.exit_code == 0),
                    Err(e) => {
                        let reason = category(&e);
                        let status = session
                            .local_status_for(Some(reason), Some(&record.generation))
                            .unwrap_or_else(|_| super::projection::unknown(&id, reason));
                        (status, false)
                    }
                }
            }
        })
        .buffered(4);
    let mut results = Vec::new();
    let mut success = true;
    while let Some((status, ok)) = probes.next().await {
        success &= ok;
        results.push(status);
    }
    Ok((results, success))
}
