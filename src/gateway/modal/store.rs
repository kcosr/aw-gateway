//! Durable session state for one controller. Operation locks live for the
//! duration of a command. A metadata guard serializes only local reads and
//! transitions, including cross-context capacity decisions and retirement.
//! Stop deliberately needs only the latter. Never hold it over a provider call.
mod clock;
mod files;
mod mounts;
mod record;
#[cfg(test)]
mod tests;

use crate::config::GatewayConfig;
use crate::context::RuntimeContext;
use crate::paths::UserContext;
use anyhow::{Context, Result, ensure};
use record::Scope;
use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

pub(super) use clock::Stamp;
pub(in crate::gateway) use mounts::check_mount;
#[cfg(feature = "peer")]
pub(super) use record::digest;
pub(super) use record::{Command, Delivery, Identity, Phase, Receipt, Record};

#[derive(Debug)]
pub(super) struct StateVersion;

impl std::fmt::Display for StateVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported Modal state version")
    }
}
impl std::error::Error for StateVersion {}

// Validate declarations on config validation and execution paths. A newly
// conflicting mount must not prevent status or cleanup of an existing session.
pub(in crate::gateway) fn check_config(cfg: &GatewayConfig) -> Result<()> {
    if let Some(modal) = &cfg.modal {
        mounts::check_config(cfg, &UserContext::current()?, &modal.config_file)?;
    }
    Ok(())
}

pub(in crate::gateway) fn is_permissions_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(libc::ELOOP)
    })
}

#[derive(Debug)]
pub(super) struct Store {
    scope: Scope,
    dir: PathBuf,
}

#[derive(Debug)]
pub(super) struct Operation {
    _file: File,
    identity: Identity,
}

#[derive(Debug)]
pub(super) struct Metadata<'a> {
    store: &'a Store,
    _file: File,
}

impl Store {
    pub fn new(cfg: &GatewayConfig) -> Result<Self> {
        let user = UserContext::current()?;
        Self::at(user.uid, &cfg.source_path, &user.state_dir())
    }

    pub fn has_scope(&self) -> Result<bool> {
        files::exists(&self.dir)
    }

    pub(super) fn at(uid: u32, root: &Path, state: &Path) -> Result<Self> {
        let scope = Scope::new(uid, root)?;
        let dir = std::path::absolute(state)?
            .join("modal/v1")
            .join(scope.key());
        Ok(Self { scope, dir })
    }

    /// Names this controller's state by its user and root config path.
    #[cfg(feature = "peer")]
    pub fn key(&self) -> String {
        self.scope.key()
    }

    pub fn identity(
        &self,
        target: &str,
        session_id: &str,
        context: &RuntimeContext,
    ) -> Result<Identity> {
        self.scope.identity(target, session_id, context)
    }

    fn active(&self, key: &str) -> PathBuf {
        self.dir.join("active").join(format!("{key}.json"))
    }

    fn issued(&self, key: &str) -> PathBuf {
        self.dir.join("issued").join(key)
    }

    fn receipt(&self, key: &str) -> PathBuf {
        self.dir.join("receipts").join(format!("{key}.json"))
    }

    fn operation_lock(&self, key: &str, create: bool) -> Result<Option<File>> {
        let path = self.dir.join("locks").join(format!("{key}.lock"));
        if let Some(file) = files::open_lock(&path)? {
            return Ok(Some(file));
        }
        if !create {
            return Ok(None);
        }
        // A lost lock inode may still be held by another process. Only a
        // session without any durable state may establish a new one.
        if files::exists(&self.active(key))?
            || files::exists(&self.receipt(key))?
            || files::exists(&self.issued(key))?
        {
            return Ok(Some(
                files::open_lock(&path)?.context("missing Modal operation lock")?,
            ));
        }
        Ok(Some(files::create_lock(&path)?))
    }

    fn try_lock(&self, id: &Identity, create: bool) -> Result<Option<Operation>> {
        id.validate(&self.scope)?;
        let file = self
            .operation_lock(&id.key(), create)?
            .context("missing Modal operation lock")?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Operation {
                _file: file,
                identity: id.clone(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e).context("lock Modal operation"),
        }
    }

    pub fn try_operation(&self, id: &Identity, create: bool) -> Result<Option<Operation>> {
        ensure!(
            files::layout(&self.dir, create)?,
            "missing Modal state directory"
        );
        self.try_lock(id, create)
    }

    pub fn metadata(&self, create: bool) -> Result<Option<Metadata<'_>>> {
        if !files::layout(&self.dir, create)? {
            return Ok(None);
        }
        let file = files::open_lock(&self.dir.join("metadata.lock"))?
            .context("missing Modal metadata lock")?;
        ensure!(file.metadata()?.len() == 0, "invalid Modal metadata lock");
        file.lock().context("lock Modal metadata")?;
        Ok(Some(Metadata {
            store: self,
            _file: file,
        }))
    }
}

impl Metadata<'_> {
    // Nonblocking probe only. Mutation paths obtain the operation lock first.
    pub fn busy(&self, id: &Identity) -> Result<bool> {
        Ok(self.store.try_lock(id, false)?.is_none())
    }

    fn current(&self, id: &Identity) -> Result<(Option<Record>, Option<Receipt>)> {
        id.validate(&self.store.scope)?;
        let (active, receipt) = self.current_key(&id.key())?;
        ensure!(
            active.as_ref().is_none_or(|r| &r.identity == id)
                && receipt.as_ref().is_none_or(|r| &r.identity == id),
            "Modal session identity mismatch"
        );
        Ok((active, receipt))
    }

    fn current_key(&self, key: &str) -> Result<(Option<Record>, Option<Receipt>)> {
        let active: Option<Record> = files::read(&self.store.active(key))?;
        let receipt: Option<Receipt> = files::read(&self.store.receipt(key))?;
        let lock = self.store.operation_lock(key, false)?;
        let claim = files::open_lock(&self.store.issued(key))?;
        if let Some(file) = &claim {
            ensure!(
                file.metadata()?.len() == 0,
                "invalid Modal allocation marker"
            );
        }
        if active.is_none() && receipt.is_none() {
            ensure!(
                claim.is_none()
                    && lock
                        .map(|f| f.metadata())
                        .transpose()?
                        .is_none_or(|m| m.len() == 0),
                "lost Modal session record"
            );
            return Ok((None, None));
        }
        let sealed = lock
            .context("missing Modal operation lock")?
            .metadata()?
            .len()
            == 1;
        if let Some(record) = &active {
            record.validate(&self.store.scope)?;
            ensure!(record.identity.key() == key, "Modal record key mismatch");
            ensure!(
                record.phase == Phase::Checking
                    || (sealed && (claim.is_some() || receipt.is_some())),
                "unsealed Modal reservation"
            );
        }
        if let Some(done) = &receipt {
            done.validate(&self.store.scope)?;
            ensure!(
                sealed && done.identity.key() == key,
                "Modal receipt key mismatch"
            );
            // A crash between committing the receipt and unlinking active
            // leaves both. Only the matching terminal receipt can supersede it.
            if let Some(record) = &active {
                ensure!(
                    record.identity == done.identity
                        && record.generation == done.generation
                        && record.revision.checked_add(1) == Some(done.revision)
                        && record.max_lifetime_seconds == done.max_lifetime_seconds
                        && record.idle_timeout_seconds == done.idle_timeout_seconds,
                    "conflicting Modal retirement receipt"
                );
            }
        }
        Ok((active, receipt))
    }

    pub fn get(&self, id: &Identity) -> Result<Option<Record>> {
        let (active, done) = self.current(id)?;
        Ok(active.filter(|_| done.is_none()))
    }

    pub fn receipt(&self, id: &Identity) -> Result<Option<Receipt>> {
        Ok(self.current(id)?.1)
    }

    pub fn inventory(&self) -> Result<Vec<Record>> {
        Ok(self
            .physical_inventory()?
            .into_iter()
            .filter_map(|(record, receipt)| receipt.is_none().then_some(record))
            .collect())
    }

    // Scan and validate the entire index before returning any work. A
    // committed receipt ends a session even if the last two unlinks failed.
    pub fn physical_inventory(&self) -> Result<Vec<(Record, Option<Receipt>)>> {
        let mut keys = BTreeSet::new();
        for entry in std::fs::read_dir(self.store.dir.join("active"))? {
            let path = entry?.path();
            let key = path
                .file_stem()
                .and_then(|v| v.to_str())
                .context("invalid Modal inventory path")?;
            ensure!(
                record::hex(key, 64) && path == self.store.active(key),
                "invalid Modal inventory entry"
            );
            keys.insert(key.to_owned());
        }
        // A lost active file must not appear to free capacity. Check only
        // outstanding allocation markers, never historical locks or receipts.
        for entry in std::fs::read_dir(self.store.dir.join("issued"))? {
            let name = entry?.file_name();
            let key = name.to_str().context("invalid Modal allocation marker")?;
            ensure!(keys.contains(key), "missing issued Modal reservation");
        }
        let mut records = Vec::new();
        for key in keys {
            let (active, receipt) = self.current_key(&key)?;
            records.push((active.context("missing Modal inventory record")?, receipt));
        }
        records.sort_by(|(a, _), (b, _)| {
            let (x, y) = (&a.identity, &b.identity);
            (&x.target, &x.context, &x.session_id).cmp(&(&y.target, &y.context, &y.session_id))
        });
        Ok(records)
    }

    pub fn finish_retirement(
        &self,
        expected: &Record,
        receipt: &Receipt,
        operation: &Operation,
        dry: bool,
    ) -> Result<()> {
        // Recheck both files after obtaining the operation lock. Never
        // unlink an active generation based on the inventory snapshot alone.
        let (active, done) = self.current(&expected.identity)?;
        ensure!(
            operation.identity == expected.identity
                && active.as_ref() == Some(expected)
                && done.as_ref() == Some(receipt),
            "Modal retirement changed"
        );
        if !dry {
            self.remove_active(&expected.identity.key())?;
        }
        Ok(())
    }

    pub fn reserve(&self, record: &Record, limit: usize) -> Result<()> {
        ensure!(
            self.current(&record.identity)? == (None, None),
            "Modal session already used"
        );
        self.write_reservation(record, limit)
    }

    // This operation alone can change a generation. A sealed key and an
    // issued marker can outlive a crash before the Creating commit. Keep
    // both intact and let the next authorization repeat those steps.
    pub fn replace_checking(
        &self,
        operation: &Operation,
        previous: &Record,
        next: &Record,
        limit: usize,
    ) -> Result<()> {
        self.check(previous)?;
        ensure!(
            operation.identity == previous.identity
                && previous.phase == Phase::Checking
                && previous.identity == next.identity
                && previous.generation != next.generation
                && previous.app_id == next.app_id
                && previous.app == next.app
                && previous.environment == next.environment,
            "cannot replace Modal reservation"
        );
        self.write_reservation(next, limit)
    }

    fn write_reservation(&self, record: &Record, limit: usize) -> Result<()> {
        record.validate(&self.store.scope)?;
        let id = &record.identity;
        ensure!(
            record.phase == Phase::Checking && record.revision == 1,
            "expected new Modal reservation"
        );
        ensure!(
            self.busy(id)?,
            "Modal reservation requires an operation lock"
        );
        ensure!(
            self.inventory()?
                .iter()
                .filter(|r| r.identity.target == id.target && r.identity != *id)
                .count()
                < limit,
            super::refused("capacity")
        );
        files::write(&self.store.active(&id.key()), record)
    }

    fn check(&self, expected: &Record) -> Result<()> {
        ensure!(
            self.get(&expected.identity)?.as_ref() == Some(expected),
            "Modal session changed"
        );
        Ok(())
    }

    // The never-replaced lock retains a byte after retirement. A lost
    // receipt cannot turn a used ID into permission to create a replacement.
    fn mark_issued(&self, key: &str, issued: bool) -> Result<()> {
        let lock = self
            .store
            .operation_lock(key, false)?
            .context("missing Modal operation lock")?;
        lock.set_len(u64::from(issued))?;
        lock.sync_all()?;
        Ok(())
    }

    fn remove_active(&self, key: &str) -> Result<()> {
        let marker = self.store.issued(key);
        if files::exists(&marker)? {
            files::remove(&marker)?;
        }
        files::remove(&self.store.active(key))
    }

    pub fn commit(&self, expected: &Record, next: &mut Record) -> Result<()> {
        self.check(expected)?;
        expected.validate_transition(next)?;
        next.validate(&self.store.scope)?;
        let mut updated = next.clone();
        updated.revision = expected
            .revision
            .checked_add(1)
            .context("Modal revision overflow")?;
        let key = expected.identity.key();
        if expected.phase == Phase::Checking && next.phase != Phase::Checking {
            self.mark_issued(&key, true)?;
            files::create_lock(&self.store.issued(&key))?;
        }
        files::write(&self.store.active(&key), &updated)?;
        *next = updated;
        Ok(())
    }

    // No create could have been authorized for a Checking reservation.
    pub fn discard(&self, expected: &Record) -> Result<()> {
        self.check(expected)?;
        ensure!(
            expected.phase == Phase::Checking && expected.sandbox_id.is_none(),
            "cannot discard a Modal session with a cleanup obligation"
        );
        let key = expected.identity.key();
        self.mark_issued(&key, false)?;
        self.remove_active(&key)
    }

    pub fn retire(&self, expected: &Record, reason: &str, ended_unix_ms: u64) -> Result<()> {
        self.check(expected)?;
        let receipt = Receipt {
            identity: expected.identity.clone(),
            generation: expected.generation.clone(),
            revision: expected
                .revision
                .checked_add(1)
                .context("Modal revision overflow")?,
            reason: reason.to_owned(),
            ended_unix_ms,
            max_lifetime_seconds: expected.max_lifetime_seconds,
            idle_timeout_seconds: expected.idle_timeout_seconds,
        };
        receipt.validate(&self.store.scope)?;
        let key = expected.identity.key();
        if expected.phase == Phase::Checking {
            self.mark_issued(&key, true)?;
        }
        files::write(&self.store.receipt(&key), &receipt)?;
        self.remove_active(&key)
    }
}
