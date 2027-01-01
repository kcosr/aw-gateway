//! Only a session launch or a successful admission creates an obligation.
//! A warm container has an instance label, but no outstanding record.
use super::super::{
    Runtime,
    host_socket_exposures::PreparedContainerInputs,
    session::{FileLock, SessionGuard},
    token::random_hex_token,
};
use crate::config::{
    ContainerRuntimeType, GatewayConfig, IdleCleanupAction, IdleCleanupConfig, IdleCleanupOwner,
    TargetMode, parse_duration,
};
use crate::context::context_from_labels;
use crate::fileutil::{self, AtomicWritePolicy, DurabilityPolicy, FileModePolicy};
use crate::paths::UserContext;
use crate::runtime::{ContainerInspect, ContainerRunSpec};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CREATION: &str = "io.aw-gateway.creation_id";
const SCOPE: &str = "io.aw-gateway.state_scope";

#[derive(Debug)]
pub(in crate::gateway) struct Admission {
    pub(super) creation: String,
    _holder: FileLock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Active,
    Stopping,
    Removing,
    Removed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub creation: String,
    pub generation: String,
    pub endpoint: String,
    pub scope: String,
    pub target: String,
    pub session_id: String,
    pub context: BTreeMap<String, String>,
    pub container: String,
    // None covers a launcher killed between runtime create and first inspect.
    pub runtime_id: Option<String>,
    pub grace: Duration,
    pub timeout: Duration,
    pub remove: bool,
    pub preserve: Vec<String>,
    pub control_dir: PathBuf,
    pub agent: bool,
    pub ssh_bridge: bool,
    pub idle_since: Option<IdleSince>,
    pub stage: Stage,
    pub post_stop_pending: bool,
}

/// The shorter elapsed interval is conservative across clock steps and reboots.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct IdleSince {
    wall: Duration,
    uptime: Duration,
}

impl IdleSince {
    pub fn now() -> anyhow::Result<Self> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts points to an initialized, writable timespec.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            wall: SystemTime::now().duration_since(UNIX_EPOCH)?,
            uptime: Duration::new(ts.tv_sec.try_into()?, ts.tv_nsec.try_into()?),
        })
    }

    pub fn elapsed(&self, now: &Self) -> Option<Duration> {
        Some(
            now.wall
                .checked_sub(self.wall)?
                .min(now.uptime.checked_sub(self.uptime)?),
        )
    }
}

pub(super) fn directory(user: &UserContext, cfg: &GatewayConfig) -> PathBuf {
    let key = Sha256::digest(cfg.source_path.as_os_str().as_encoded_bytes());
    user.state_dir().join("reconcile").join(format!("{key:x}"))
}

pub(super) fn valid_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Record {
    pub fn read(path: &Path) -> anyhow::Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0
                && meta.nlink() == 1,
            "expected a private cleanup record"
        );
        const MAX_RECORD: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_RECORD, "cleanup record too large");
        let record: Self = serde_json::from_slice(&bytes).context("invalid cleanup record")?;
        ensure!(
            valid_id(&record.creation)
                && path.file_stem() == Some(record.creation.as_ref())
                && valid_id(&record.generation),
            "invalid cleanup record identity"
        );
        Ok(Some(record))
    }

    pub fn save(&self, rt: &Runtime) -> anyhow::Result<()> {
        let path = rt.record_path(&self.creation);
        fileutil::ensure_private_dir(path.parent().unwrap())?;
        fileutil::atomic_write_file(
            &path,
            &serde_json::to_vec(self)?,
            AtomicWritePolicy::new(
                FileModePolicy::Fixed(0o600),
                DurabilityPolicy::FILE_AND_PARENT,
            ),
        )
        .context("persist pending Gateway cleanup")
    }

    pub fn matches_runtime(&self, rt: &Runtime) -> anyhow::Result<()> {
        self.matches_session(rt)?;
        self.matches_endpoint(rt)
    }

    pub fn matches_endpoint(&self, rt: &Runtime) -> anyhow::Result<()> {
        ensure!(
            self.endpoint == rt.container_runtime.recovery_endpoint()?,
            "cleanup record runtime endpoint changed"
        );
        Ok(())
    }

    pub fn matches_session(&self, rt: &Runtime) -> anyhow::Result<()> {
        self.matches_identity(rt)?;
        ensure!(
            self.control_dir == rt.paths.control_sockets.host_dir
                && self.agent == rt.agent_control_enabled()
                && self.ssh_bridge == rt.ssh_socket_endpoint().is_some(),
            "cleanup record control sockets changed"
        );
        Ok(())
    }

    pub fn matches_identity(&self, rt: &Runtime) -> anyhow::Result<()> {
        if let Some(id) = &self.runtime_id {
            self.check_runtime_id(rt, id)?;
        }
        ensure!(
            rt.identity.container_name == self.container
                && rt.identity.target_name == self.target
                && rt.identity.session_id.as_ref() == Some(&self.session_id)
                && rt.context.as_map() == &self.context
                && self.scope == rt.state_scope()?,
            "cleanup record does not match target, session or state directory"
        );
        Ok(())
    }

    pub fn verify(&self, rt: &Runtime, inspect: &ContainerInspect) -> anyhow::Result<()> {
        rt.validate_labels(inspect)?;
        self.verify_instance(rt, inspect)
    }

    pub fn verify_instance(&self, rt: &Runtime, inspect: &ContainerInspect) -> anyhow::Result<()> {
        self.check_runtime_id(rt, &inspect.id)?;
        rt.validate_recovery_scope(inspect)?;
        ensure!(
            rt.creation_id(inspect) == Some(&self.creation)
                && self.runtime_id.as_ref().is_none_or(|id| *id == inspect.id),
            "container instance changed"
        );
        Ok(())
    }

    fn check_runtime_id(&self, rt: &Runtime, id: &str) -> anyhow::Result<()> {
        if rt.container_runtime.kind() == ContainerRuntimeType::AppleContainer {
            ensure!(id == self.container, "unexpected Apple Container identity");
        } else {
            ensure!(valid_id(id), "expected full runtime ID");
        }
        Ok(())
    }

    pub fn merge_policy(&mut self, policy: &IdleCleanupConfig, remove: bool) -> anyhow::Result<()> {
        self.grace = self
            .grace
            .max(duration(&policy.idle_grace, Duration::ZERO)?);
        self.timeout = self
            .timeout
            .max(duration(&policy.shutdown_timeout, Duration::from_secs(10))?);
        self.remove &= remove;
        for name in &policy.preserve_processes {
            if !self.preserve.contains(name) {
                self.preserve.push(name.clone());
            }
        }
        Ok(())
    }
}

fn duration(value: &Option<String>, default: Duration) -> anyhow::Result<Duration> {
    Ok(value
        .as_deref()
        .map(parse_duration)
        .transpose()?
        .unwrap_or(default))
}

impl Runtime {
    pub(in crate::gateway) fn recoverable_policy(&self) -> Option<&IdleCleanupConfig> {
        self.target.idle_cleanup.as_ref().filter(|policy| {
            self.target.mode == TargetMode::Ephemeral
                && self.target.stop_when_idle
                && policy.owner == IdleCleanupOwner::Gateway
                && policy.action == IdleCleanupAction::ExitContainer
        })
    }

    pub(in crate::gateway) fn record_path(&self, creation: &str) -> PathBuf {
        directory(&self.identity.user, &self.cfg).join(format!("{creation}.json"))
    }

    fn state_scope(&self) -> anyhow::Result<String> {
        let mut hash = Sha256::new();
        hash.update(b"aw-gateway/state-scope/v1");
        #[cfg(target_os = "linux")]
        hash.update(std::fs::read("/etc/machine-id")?);
        #[cfg(target_os = "macos")]
        {
            let mut uuid = [0u8; 16];
            let timeout = libc::timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            // SAFETY: gethostuuid writes one 16-byte UUID to the supplied buffer.
            if unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &timeout) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            hash.update(uuid);
        }
        // A daemon replacement on the same socket cannot prove removal.
        if let Some(engine) = &self.docker_owner_engine {
            hash.update(b"docker-owner\0");
            hash.update(engine.as_bytes());
            hash.update([0]);
        }
        hash.update(self.identity.user.uid.to_le_bytes());
        hash.update(
            directory(&self.identity.user, &self.cfg)
                .as_os_str()
                .as_encoded_bytes(),
        );
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(in crate::gateway) fn creation_id<'a>(
        &self,
        inspect: &'a ContainerInspect,
    ) -> Option<&'a str> {
        inspect.config.labels.get(CREATION).map(String::as_str)
    }

    pub(in crate::gateway) fn validate_recovery_scope(
        &self,
        inspect: &ContainerInspect,
    ) -> anyhow::Result<()> {
        let Some(id) = self.creation_id(inspect) else {
            return Ok(());
        };
        let labels = &inspect.config.labels;
        ensure!(
            valid_id(id)
                && labels.get(SCOPE) == Some(&self.state_scope()?)
                && inspect.name == self.identity.container_name
                && labels.get("io.aw-gateway.session_id") == self.identity.session_id.as_ref()
                && labels
                    .get("io.aw-gateway.mode")
                    .is_some_and(|mode| mode == "ephemeral")
                && labels.contains_key("io.aw-gateway.workspace.source")
                && labels.contains_key("io.aw-gateway.access")
                && context_from_labels(labels) == *self.context.as_map(),
            "container belongs to another Gateway state directory, configuration or session"
        );
        Ok(())
    }

    pub(in crate::gateway) fn label_recovery_start(
        &self,
        spec: &mut ContainerRunSpec,
        creation: Option<&str>,
    ) -> anyhow::Result<()> {
        if let Some(id) = creation {
            spec.labels.insert(CREATION.into(), id.into());
            spec.labels.insert(SCOPE.into(), self.state_scope()?);
        }
        Ok(())
    }

    fn new_record(&self, creation: &str, policy: &IdleCleanupConfig) -> anyhow::Result<Record> {
        let mut record = Record {
            creation: creation.into(),
            generation: random_hex_token()?,
            endpoint: self.container_runtime.recovery_endpoint()?,
            scope: self.state_scope()?,
            target: self.identity.target_name.clone(),
            session_id: self
                .identity
                .session_id
                .clone()
                .context("missing ephemeral session")?,
            context: self.context.as_map().clone(),
            container: self.identity.container_name.clone(),
            runtime_id: None,
            grace: Duration::ZERO,
            timeout: Duration::ZERO,
            remove: self.target.remove_on_stop,
            preserve: Vec::new(),
            control_dir: self.paths.control_sockets.host_dir.clone(),
            agent: self.agent_control_enabled(),
            ssh_bridge: self.ssh_socket_endpoint().is_some(),
            idle_since: None,
            stage: Stage::Active,
            post_stop_pending: false,
        };
        record.merge_policy(policy, self.target.remove_on_stop)?;
        Ok(record)
    }

    pub(in crate::gateway) fn prepare_recovery_start(
        &self,
        existing: Option<&ContainerInspect>,
        prepared: &PreparedContainerInputs,
        for_session: bool,
    ) -> anyhow::Result<Option<String>> {
        let Some(policy) = self.recoverable_policy() else {
            return Ok(None);
        };
        if let Err(error) = self
            .container_runtime
            .recovery_endpoint()
            .and_then(|_| self.state_scope())
        {
            tracing::warn!(%error, "instance is outside local recovery scope");
            return Ok(None);
        }
        let id = match existing {
            Some(inspect) => match self.creation_id(inspect) {
                Some(id) => id.to_owned(),
                None => return Ok(None),
            },
            None => random_hex_token()?,
        };
        // The lifecycle lock has already created the state directory. Never
        // expose a cleanup record or its locking files via a guest mount.
        let state = self.identity.user.state_dir().canonicalize()?;
        for path in
            std::iter::once(&self.paths.workspace).chain(prepared.mounts.iter().map(|m| &m.source))
        {
            let Ok(mount) = path.canonicalize() else {
                tracing::warn!(
                    "could not resolve guest mount, disabling recovery for this instance"
                );
                return Ok(None);
            };
            if state.starts_with(&mount)
                || mount.starts_with(state.join("reconcile"))
                || mount.starts_with(state.join("locks"))
            {
                tracing::warn!(
                    "guest mount overlaps Gateway state, disabling recovery for this instance"
                );
                return Ok(None);
            }
        }
        // Establish the stable lock file even for a warm start, so a failed
        // start can check for other holders before rolling back.
        let _holder = self.hold_session()?;
        if for_session {
            let mut record = self.new_record(&id, policy)?;
            record.runtime_id = existing.map(|inspect| inspect.id.clone());
            record.save(self)?;
        }
        Ok(Some(id))
    }

    fn pending_owner_start(&self, creation: &str) -> anyhow::Result<Record> {
        let record =
            Record::read(&self.record_path(creation))?.context("missing owner startup record")?;
        record.matches_runtime(self)?;
        ensure!(
            record.stage == Stage::Active,
            "owner startup record changed"
        );
        Ok(record)
    }

    pub(in crate::gateway) fn pin_owner_start(
        &self,
        creation: &str,
        id: &str,
    ) -> anyhow::Result<()> {
        let mut record = self.pending_owner_start(creation)?;
        ensure!(record.runtime_id.is_none(), "owner instance already pinned");
        record.check_runtime_id(self, id)?;
        record.runtime_id = Some(id.to_owned());
        record.save(self)
    }

    // If the owner dies during startup rollback, the next sweep can distinguish
    // an interrupted removal from a create that has yet to finish.
    pub(in crate::gateway) fn mark_owner_removing(
        &self,
        creation: &str,
        inspect: &ContainerInspect,
    ) -> anyhow::Result<()> {
        let mut record = self.pending_owner_start(creation)?;
        record.verify(self, inspect)?;
        record.runtime_id = Some(inspect.id.clone());
        record.stage = Stage::Removing;
        record.save(self)
    }

    pub(in crate::gateway) fn admit_recovery(
        &self,
        inspect: &ContainerInspect,
        session: Option<&mut SessionGuard>,
    ) -> anyhow::Result<()> {
        self.validate_recovery_scope(inspect)?;
        let Some(id) = self.creation_id(inspect) else {
            return Ok(());
        };
        let path = self.record_path(id);
        let Some(session) = session else {
            if path.try_exists()? && !self.sessions_busy()? && !self.has_live_markers()? {
                fileutil::remove_if_exists(&path)?;
            }
            return Ok(());
        };
        let admission = Admission {
            creation: id.into(),
            _holder: self.hold_session()?,
        };
        let Some(policy) = self.recoverable_policy() else {
            fileutil::remove_if_exists(&path)?;
            session.recovery = Some(admission);
            return Ok(());
        };
        let mut record = match Record::read(&path)? {
            Some(mut rec) => {
                // The exact inspected ID and creation label bind a live
                // attach even across innocuous environment changes. A later
                // unattended sweep still requires the recorded endpoint.
                rec.matches_session(self)?;
                rec.verify(self, inspect)?;
                rec.merge_policy(policy, self.target.remove_on_stop)?;
                rec.generation = random_hex_token()?;
                rec.idle_since = None;
                rec.stage = Stage::Active;
                rec.post_stop_pending = false;
                rec
            }
            None => self.new_record(id, policy)?,
        };
        record.check_runtime_id(self, &inspect.id)?;
        record.runtime_id = Some(inspect.id.clone());
        record.save(self)?;
        session.recovery = Some(admission);
        Ok(())
    }

    pub(in crate::gateway) fn discard_recovery(&self, id: &str) {
        if valid_id(id)
            && let Err(err) = fileutil::remove_if_exists(&self.record_path(id))
        {
            tracing::warn!(error = %err, "could not retire Gateway cleanup record");
        }
    }
}
