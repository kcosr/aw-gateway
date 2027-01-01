use super::clock::{Stamp, valid_unix_ms};
use crate::config::{
    ModalConfig, ModalTarget, ResourceBindings, ResourcePlan, ResourceSelection, validate_name,
};
use crate::context::{MAX_CONTEXT_ENTRIES, RuntimeContext, validate_context_slug};
use crate::gateway::session::validate_session_id;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub(in crate::gateway::modal) fn digest(domain: &[u8], parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"aw-gateway/modal/v1/");
    hash.update(domain);
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub uid: u32,
    // The selected absolute path is stable across a symlink retarget.
    // Preserve Unix path bytes without a lossy conversion to text.
    root: Vec<u8>,
}

impl Scope {
    pub fn new(uid: u32, root: &Path) -> Result<Self> {
        ensure!(
            root.is_absolute(),
            "Modal requires an absolute root config path"
        );
        Ok(Self {
            uid,
            root: root.as_os_str().as_encoded_bytes().to_owned(),
        })
    }

    pub fn key(&self) -> String {
        digest(b"scope", &[&self.uid.to_be_bytes(), &self.root])
    }

    pub fn identity(
        &self,
        target: &str,
        session_id: &str,
        context: &RuntimeContext,
    ) -> Result<Identity> {
        let id = Identity {
            scope: self.clone(),
            target: target.into(),
            session_id: session_id.into(),
            context: context.as_map().clone(),
        };
        id.validate(self)?;
        Ok(id)
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct Identity {
    scope: Scope,
    pub target: String,
    pub session_id: String,
    pub context: BTreeMap<String, String>,
}

impl Identity {
    pub(super) fn key(&self) -> String {
        let count = (self.context.len() as u64).to_be_bytes();
        let mut parts = vec![self.target.as_bytes(), &count];
        for (name, val) in &self.context {
            parts.extend([name.as_bytes(), val.as_bytes()]);
        }
        parts.push(self.session_id.as_bytes());
        digest(b"key", &parts)
    }

    pub(super) fn validate(&self, scope: &Scope) -> Result<()> {
        ensure!(
            &self.scope == scope
                && self.context.len() <= MAX_CONTEXT_ENTRIES
                && validate_name("target", &self.target).is_ok()
                && validate_session_id(&self.session_id).is_ok()
                && self
                    .context
                    .iter()
                    .all(|(k, v)| validate_context_slug(k).is_ok()
                        && validate_context_slug(v).is_ok()),
            "invalid Modal session identity"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gateway::modal) enum Phase {
    Checking,
    Creating,
    Starting,
    Ready,
    Executing,
    Stopping,
    CleanupPending,
}

impl Phase {
    fn stops(self) -> bool {
        matches!(self, Self::Stopping | Self::CleanupPending)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gateway::modal) enum Delivery {
    Pending,
    Rejected,
    Complete,
    InputIncomplete,
    OutputIncomplete,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct Command {
    pub operation_id: String,
    pub launch: Option<String>,
    pub process_id: Option<String>,
    pub acknowledged_at: Option<Stamp>,
    pub timeout_seconds: u64,
    pub started_at: Stamp,
    pub delivery: Delivery,
    pub exit_code: Option<i32>,
}

impl Command {
    fn validate(&self) -> Result<()> {
        self.started_at.validate()?;
        if let Some(stamp) = &self.acknowledged_at {
            stamp.validate()?;
        }
        ensure!(
            hex(&self.operation_id, 32)
                && self
                    .launch
                    .as_ref()
                    .is_none_or(|v| validate_name("launch", v).is_ok())
                && self
                    .process_id
                    .as_ref()
                    .is_none_or(|v| v.strip_prefix("ex-").is_some_and(|id| hex(id, 32)))
                && self.acknowledged_at.is_some() == self.process_id.is_some()
                && (6..=86_400).contains(&self.timeout_seconds)
                && self
                    .exit_code
                    .is_none_or(|v| self.process_id.is_some() && (0..=255).contains(&v))
                && (self.delivery != Delivery::Complete || self.exit_code.is_some()),
            "invalid Modal command record"
        );
        ensure!(
            self.delivery != Delivery::Rejected || self.process_id.is_none(),
            "rejected command cannot have a process"
        );
        Ok(())
    }

    fn follows(&self, old: &Self) -> bool {
        self.operation_id == old.operation_id
            && self.launch == old.launch
            && self.started_at == old.started_at
            && self.timeout_seconds == old.timeout_seconds
            && (old.process_id.is_none()
                || (self.process_id == old.process_id
                    && self.acknowledged_at == old.acknowledged_at))
            && (old.delivery == Delivery::Pending || old.delivery == self.delivery)
            && (old.exit_code.is_none() || old.exit_code == self.exit_code)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct Record {
    pub identity: Identity,
    pub revision: u64,
    pub generation: String,
    pub name: String,
    pub app_id: String,
    pub environment: String,
    pub app: String,
    pub image: String,
    pub fingerprint: String,
    pub resources: ResourcePlan,
    pub bindings: ResourceBindings,
    pub max_lifetime_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub created_at: Stamp,
    pub expires_unix_ms: u64,
    pub phase: Phase,
    pub previous_phase: Option<Phase>,
    pub sandbox_id: Option<String>,
    pub command: Option<Command>,
    pub reason: Option<String>,
    // Names the one process that may use this guest. It is fixed at
    // reservation, so a later configuration edit cannot release the guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

fn fingerprint(cfg: &ModalConfig, target: &ModalTarget) -> String {
    // Resources and bindings are immutable creation facts in the record.
    // Edits to the admission policy must not strand the existing VM.
    digest(
        b"creation",
        &[
            cfg.environment.as_bytes(),
            cfg.app.as_bytes(),
            cfg.app_id.as_bytes(),
            target.image.as_bytes(),
            target.workdir.as_bytes(),
            b"vm",
            // Preserve existing fingerprints for the blocked default.
            if target.network_enabled {
                b"allow_network"
            } else {
                b"block_network"
            },
            b"no_oidc",
            b"/bin/sleep",
            b"infinity",
            &target.idle_timeout.as_secs().to_be_bytes(),
            &target.max_lifetime.as_secs().to_be_bytes(),
        ],
    )
}

pub(super) fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn provider_id(value: &str, prefix: &str) -> bool {
    value.len() <= 128
        && value
            .strip_prefix(prefix)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric()))
}

fn provider_name(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn category(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn limits(lifetime: u64, idle: u64) -> bool {
    (60..=86_400).contains(&lifetime) && (1..lifetime).contains(&idle)
}

impl Record {
    pub fn new(
        identity: Identity,
        cfg: &ModalConfig,
        target: &ModalTarget,
        selection: &ResourceSelection,
    ) -> Result<Self> {
        selection
            .validate()
            .map_err(super::super::invalid_resources)?;
        let generation = crate::random::random_hex(16)?;
        let owner = match &target.owner_profiles {
            Some(_) => Some(crate::random::random_hex(16)?),
            None => None,
        };
        let created_at = Stamp::now()?;
        let max_lifetime_seconds = target.max_lifetime.as_secs();
        let idle_timeout_seconds = target.idle_timeout.as_secs();
        ensure!(
            limits(max_lifetime_seconds, idle_timeout_seconds),
            "invalid Modal limits"
        );
        Ok(Self {
            identity,
            revision: 1,
            name: format!("aw-{generation}"),
            generation,
            app_id: cfg.app_id.clone(),
            environment: cfg.environment.clone(),
            app: cfg.app.clone(),
            image: target.image.clone(),
            fingerprint: fingerprint(cfg, target),
            resources: selection.resources.clone(),
            bindings: selection.bindings.clone(),
            max_lifetime_seconds,
            idle_timeout_seconds,
            expires_unix_ms: created_at.unix_ms + max_lifetime_seconds * 1000,
            created_at,
            phase: Phase::Checking,
            previous_phase: None,
            sandbox_id: None,
            command: None,
            reason: None,
            owner,
        })
    }

    pub fn authority_matches(&self, cfg: &ModalConfig) -> bool {
        self.app_id == cfg.app_id && self.environment == cfg.environment && self.app == cfg.app
    }

    pub fn selection(&self) -> ResourceSelection {
        ResourceSelection {
            resources: self.resources.clone(),
            bindings: self.bindings.clone(),
        }
    }

    pub fn matches(&self, cfg: &ModalConfig, target: &ModalTarget) -> bool {
        self.authority_matches(cfg)
            && self.image == target.image
            && self.max_lifetime_seconds == target.max_lifetime.as_secs()
            && self.idle_timeout_seconds == target.idle_timeout.as_secs()
            && self.fingerprint == fingerprint(cfg, target)
            && self.owner.is_some() == target.owner_profiles.is_some()
    }

    pub(super) fn validate(&self, scope: &Scope) -> Result<()> {
        self.identity.validate(scope)?;
        self.created_at.validate()?;
        self.selection()
            .validate()
            .map_err(super::super::invalid_resources)?;
        ensure!(
            self.revision > 0
                && hex(&self.generation, 32)
                && self.name == format!("aw-{}", self.generation)
                && hex(&self.fingerprint, 64)
                && provider_id(&self.app_id, "ap-")
                && provider_id(&self.image, "im-")
                && provider_name(&self.app)
                && provider_name(&self.environment)
                && self
                    .sandbox_id
                    .as_ref()
                    .is_none_or(|id| provider_id(id, "sb-"))
                && self.reason.as_deref().is_none_or(category)
                && self.owner.as_deref().is_none_or(|id| hex(id, 32))
                && limits(self.max_lifetime_seconds, self.idle_timeout_seconds)
                && valid_unix_ms(self.expires_unix_ms)
                && self.expires_unix_ms
                    == self.created_at.unix_ms + self.max_lifetime_seconds * 1000,
            "invalid Modal reservation"
        );
        if let Some(command) = &self.command {
            command.validate()?;
        }
        let origin = self.previous_phase.unwrap_or(self.phase);
        // Only a clean worker leaves an owner's guest usable. After any other
        // result it stays in Executing, where no further command can follow.
        let owned = self.owner.is_some();
        ensure!(
            self.phase.stops() == self.previous_phase.is_some()
                && !origin.stops()
                && match origin {
                    Phase::Checking => self.sandbox_id.is_none() && self.command.is_none(),
                    Phase::Creating =>
                        (self.sandbox_id.is_none() || self.phase.stops()) && self.command.is_none(),
                    Phase::Starting => self.sandbox_id.is_some() && self.command.is_none(),
                    Phase::Ready =>
                        self.sandbox_id.is_some()
                            && self.command.as_ref().is_none_or(|cmd| if owned {
                                cmd.exit_code == Some(0) && cmd.delivery == Delivery::Complete
                            } else {
                                cmd.exit_code.is_some() || cmd.delivery == Delivery::Rejected
                            }),
                    Phase::Executing =>
                        self.sandbox_id.is_some()
                            && self.command.as_ref().is_some_and(|cmd| owned
                                || (cmd.delivery != Delivery::Rejected && cmd.exit_code.is_none())),
                    _ => false,
                },
            "inconsistent Modal reservation phase"
        );
        Ok(())
    }

    pub(super) fn validate_transition(&self, next: &Self) -> Result<()> {
        let mut invariant = self.clone();
        invariant.reason.clone_from(&next.reason);
        invariant.phase = next.phase;
        invariant.previous_phase = next.previous_phase;
        invariant.command.clone_from(&next.command);
        if self.sandbox_id.is_none() {
            invariant.sandbox_id.clone_from(&next.sandbox_id);
        }
        ensure!(invariant == *next, "Modal reservation identity changed");
        if next.phase.stops() {
            ensure!(
                next.previous_phase == Some(self.previous_phase.unwrap_or(self.phase))
                    && next.command == self.command,
                "Modal stop would overwrite an active operation"
            );
            return Ok(());
        }
        use Phase::*;
        ensure!(
            self.phase == next.phase
                || matches!(
                    (self.phase, next.phase),
                    (Checking, Creating)
                        | (Creating, Starting)
                        | (Starting, Ready)
                        | (Ready, Executing)
                        | (Executing, Ready)
                ),
            "invalid Modal phase transition"
        );
        let command_ok = match (self.phase, next.phase, &self.command, &next.command) {
            (Ready, Executing, old, Some(new)) => {
                old.as_ref()
                    .is_none_or(|c| c.operation_id != new.operation_id)
                    && new.process_id.is_none()
                    && new.delivery == Delivery::Pending
            }
            (Executing, _, Some(old), Some(new)) => new.follows(old),
            (_, _, old, new) => old == new,
        };
        ensure!(command_ok, "Modal command identity changed");
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct Receipt {
    pub identity: Identity,
    pub generation: String,
    pub revision: u64,
    pub reason: String,
    pub ended_unix_ms: u64,
    pub max_lifetime_seconds: u64,
    pub idle_timeout_seconds: u64,
}

impl Receipt {
    pub(super) fn validate(&self, scope: &Scope) -> Result<()> {
        self.identity.validate(scope)?;
        ensure!(
            self.revision > 1
                && hex(&self.generation, 32)
                && category(&self.reason)
                && valid_unix_ms(self.ended_unix_ms)
                && limits(self.max_lifetime_seconds, self.idle_timeout_seconds),
            "invalid Modal retirement receipt"
        );
        Ok(())
    }
}
