use super::{
    ContainerRuntimeType, IdleCleanupAction, IdleCleanupOwner, TargetAccessMethod, TargetConfig,
    TargetMode, parse_duration, validate_name,
};
use crate::config::StreamProfile;
use anyhow::{Context, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(super) fn validate_profiles(
    profiles: &BTreeMap<String, StreamProfile>,
    kind: ContainerRuntimeType,
) -> anyhow::Result<()> {
    ensure!(
        cfg!(target_os = "linux")
            && matches!(
                kind,
                ContainerRuntimeType::Podman | ContainerRuntimeType::Docker
            ),
        "owner profiles require local Podman or Docker on Linux"
    );
    validate_profile_map(profiles)
}

/// The limits every backend places on a profile map.
pub(in crate::config) fn validate_profile_map(
    profiles: &BTreeMap<String, StreamProfile>,
) -> anyhow::Result<()> {
    ensure!(
        !profiles.is_empty() && serde_json::to_vec(profiles)?.len() <= 32 * 1024,
        "owner profiles must be nonempty and fit in 32 KiB"
    );
    for (name, profile) in profiles {
        validate_name("profile", name)?;
        profile
            .validate()
            .with_context(|| format!("profile {name:?}"))?;
    }
    Ok(())
}

/// One SHA-256 per profile over its compact JSON. A controller pins the same
/// value whichever backend runs the profile.
pub(in crate::config) fn profile_digests(
    profiles: &BTreeMap<String, StreamProfile>,
) -> BTreeMap<String, String> {
    profiles
        .iter()
        .map(|(name, profile)| {
            let bytes = serde_json::to_vec(profile).expect("serializable stream profile");
            (name.clone(), format!("{:x}", Sha256::digest(bytes)))
        })
        .collect()
}

impl TargetConfig {
    pub(super) fn validate_owner(&self) -> anyhow::Result<()> {
        ensure!(
            !self.container_env.contains_key("AW_GATEWAY_OWNER"),
            "AW_GATEWAY_OWNER is reserved for the owner operation"
        );
        if self.owner_profiles.is_none() {
            ensure!(
                self.owner_pty_slots.is_none(),
                "owner_pty_slots requires owner_profiles"
            );
            return Ok(());
        }
        ensure!(
            self.mode == TargetMode::Ephemeral
                && self.access.method == TargetAccessMethod::RuntimeExec,
            "owner profiles require an ephemeral runtime_exec target"
        );
        ensure!(
            self.runtime
                .extra_run_args
                .iter()
                .all(|arg| !matches!(arg.split('=').next(), Some("--restart" | "--rm"))),
            "owner targets require Gateway-managed removal and no restart policy"
        );
        let agent = &self.container_agent;
        ensure!(
            agent.enabled
                && agent
                    .control_socket
                    .as_ref()
                    .is_none_or(crate::config::ControlSocketConfig::is_enabled)
                && agent.services.is_empty()
                && agent.service_catalog.is_none()
                && !self.container_bootstrap.enabled,
            "owner profiles require the container agent with its control socket enabled and no managed services or bootstrap"
        );
        ensure!(
            self.stop_when_idle
                && self.remove_on_stop
                && self.idle_cleanup.as_ref().is_some_and(|idle| idle.owner
                    == IdleCleanupOwner::Gateway
                    && idle.action == IdleCleanupAction::ExitContainer
                    && idle.preserve_processes.is_empty()
                    && idle
                        .idle_grace
                        .as_deref()
                        .is_none_or(|s| parse_duration(s).is_ok_and(|d| d.is_zero()))),
            "owner profiles require stop_when_idle, remove_on_stop and immediate gateway exit_container cleanup"
        );
        ensure!(
            !self.container_env.keys().any(|key| matches!(
                key.as_str(),
                "AW_CONTAINER_CONTROL_TOKEN" | "AW_AUTHENTICATED_UID" | "AW_AUTHENTICATED_GID"
            )),
            "owner control environment is reserved"
        );
        Ok(())
    }

    pub(crate) fn owner_pty_limit(&self) -> Option<u16> {
        self.owner_profiles.as_ref().map(|profiles| {
            if profiles.values().any(|p| p.pty) {
                self.owner_pty_slots.unwrap_or(4)
            } else {
                0
            }
        })
    }

    pub(crate) fn owner_profile_digests(&self) -> Option<BTreeMap<String, String>> {
        self.owner_profiles.as_ref().map(profile_digests)
    }

    // Container reuse validation considers the whole target, including removed profiles.
    pub(crate) fn owner_profiles_sha256(&self) -> Option<String> {
        self.owner_profiles.as_ref().map(|profiles| {
            let bytes = serde_json::to_vec(profiles).expect("string-keyed owner profiles");
            format!("{:x}", Sha256::digest(bytes))
        })
    }
}
