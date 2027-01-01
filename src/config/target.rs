use super::resources::{
    ContainerResourcesInput, container_resources, target_vars, validate_declarations,
};
use super::steps::{
    ContainerBootstrapStep, HostStep, LifecycleStep, LifecycleStepKey, RawContainerBootstrapStep,
    RawHostStep, RawLifecycleStep, StepKey, merge_target_step_patches, validate_raw_target_steps,
};
use super::validation::*;
use super::{
    ContainerAgentConfig, ContainerAgentConfigInput, ContainerResources, ContainerRuntimeType,
    LaunchVarConfig, ServiceConfig, validate_container_resource_args,
};
use crate::context::{ContextVarConfig, RuntimeContext};
use crate::template;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

pub(crate) const DEFAULT_EPHEMERAL_NAME_PATTERN: &str = "{image_slug}-{session_id}";

mod container_ssh;
mod idle_cleanup;
mod local_ssh;
mod owner;
pub(super) use owner::{profile_digests, validate_profile_map};

use container_ssh::overlay_target_container_ssh;
pub use container_ssh::{
    ContainerSshConfig, ContainerSshTransferConfig, LegacyScpTransferMode, SftpTransferMode,
    TargetContainerSshConfig, TargetContainerSshTransferConfig,
};
pub use idle_cleanup::{
    IdleCleanupAction, IdleCleanupConfig, IdleCleanupConfigInput, IdleCleanupOwner,
};
pub use local_ssh::{
    LocalSshBackend, LocalSshConfig, LocalSshConfigInput, LocalSshMode, LocalSshReadiness,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetAccessConfig {
    #[serde(default)]
    pub method: TargetAccessMethod,
}

impl Default for TargetAccessConfig {
    fn default() -> Self {
        Self {
            method: TargetAccessMethod::Ssh,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetAccessConfigInput {
    pub method: Option<TargetAccessMethod>,
}

impl TargetAccessConfigInput {
    fn overlay(mut self, later: &Self) -> Self {
        if let Some(method) = later.method {
            self.method = Some(method);
        }
        self
    }

    fn into_effective(self) -> TargetAccessConfig {
        TargetAccessConfig {
            method: self.method.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetAccessMethod {
    #[default]
    Ssh,
    RuntimeExec,
}

impl TargetAccessMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::RuntimeExec => "runtime_exec",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    #[serde(default = "default_workspace_path")]
    pub path: String,
    #[serde(default)]
    pub container_path: Option<String>,
    #[serde(default = "default_workspace_state_dir")]
    pub state_dir: String,
    #[serde(default)]
    pub cleanup: WorkspaceCleanup,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            path: default_workspace_path(),
            container_path: None,
            state_dir: default_workspace_state_dir(),
            cleanup: WorkspaceCleanup::Never,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfigInput {
    pub path: Option<String>,
    pub container_path: Option<String>,
    pub state_dir: Option<String>,
    pub cleanup: Option<WorkspaceCleanup>,
}

impl WorkspaceConfigInput {
    fn overlay(mut self, later: &Self) -> Self {
        if let Some(path) = &later.path {
            self.path = Some(path.clone());
        }
        if let Some(container_path) = &later.container_path {
            self.container_path = Some(container_path.clone());
        }
        if let Some(state_dir) = &later.state_dir {
            self.state_dir = Some(state_dir.clone());
        }
        if let Some(cleanup) = later.cleanup {
            self.cleanup = Some(cleanup);
        }
        self
    }

    pub(super) fn into_effective(self) -> WorkspaceConfig {
        WorkspaceConfig {
            path: self.path.unwrap_or_else(default_workspace_path),
            container_path: self.container_path,
            state_dir: self.state_dir.unwrap_or_else(default_workspace_state_dir),
            cleanup: self.cleanup.unwrap_or_default(),
        }
    }

    pub(super) fn validate_partial(&self, target_name: &str) -> anyhow::Result<()> {
        if let Some(path) = &self.path {
            if path.trim().is_empty() {
                anyhow::bail!("target {target_name:?} workspace.path must not be empty");
            }
            validate_template_with_policy(
                "target.workspace.path",
                path,
                TARGET_WORKSPACE_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if let Some(container_path) = &self.container_path {
            if container_path.trim().is_empty() {
                anyhow::bail!("target {target_name:?} workspace.container_path must not be empty");
            }
            validate_workspace_container_path_shape(target_name, container_path)?;
            validate_template_with_policy(
                "target.workspace.container_path",
                container_path,
                WORKSPACE_CONTAINER_PATH_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if let Some(state_dir) = &self.state_dir {
            if state_dir.trim().is_empty() {
                anyhow::bail!("target {target_name:?} workspace.state_dir must not be empty");
            }
            validate_workspace_state_dir_shape(target_name, state_dir)?;
            validate_template_with_policy(
                "target.workspace.state_dir",
                state_dir,
                WORKSPACE_STATE_DIR_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        Ok(())
    }

    pub(super) fn validate_context_templates(
        &self,
        field: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        if let Some(path) = &self.path {
            validate_template_with_context(
                &format!("{field}.path"),
                path,
                TARGET_WORKSPACE_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        if let Some(container_path) = &self.container_path {
            validate_template_with_context(
                &format!("{field}.container_path"),
                container_path,
                WORKSPACE_CONTAINER_PATH_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        if let Some(state_dir) = &self.state_dir {
            validate_template_with_context(
                &format!("{field}.state_dir"),
                state_dir,
                WORKSPACE_STATE_DIR_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        Ok(())
    }
}

fn validate_workspace_container_path_shape(target_name: &str, value: &str) -> anyhow::Result<()> {
    let path = Path::new(value);
    let starts_with_container_home = value == "{container_home}"
        || value
            .strip_prefix("{container_home}")
            .is_some_and(|suffix| suffix.starts_with('/'));
    if !path.is_absolute() && !starts_with_container_home {
        anyhow::bail!(
            "target {target_name:?} workspace.container_path must be an absolute path or start with {{container_home}}"
        );
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        anyhow::bail!(
            "target {target_name:?} workspace.container_path must not contain '..' components"
        );
    }
    Ok(())
}

fn validate_workspace_state_dir_shape(target_name: &str, value: &str) -> anyhow::Result<()> {
    let path = Path::new(value);
    if value == "~"
        || value.starts_with("~/")
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        anyhow::bail!(
            "target {target_name:?} workspace.state_dir must stay within the workspace mount and must not be absolute, home-relative, or contain '..' components"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSocketsConfig {
    #[serde(default = "default_control_socket_host_dir")]
    pub host_dir: String,
    #[serde(default = "default_control_socket_container_dir")]
    pub container_dir: String,
}

impl Default for ControlSocketsConfig {
    fn default() -> Self {
        Self {
            host_dir: default_control_socket_host_dir(),
            container_dir: default_control_socket_container_dir(),
        }
    }
}

impl ControlSocketsConfig {
    fn validate(&self, field: &str) -> anyhow::Result<()> {
        if self.host_dir.trim().is_empty() {
            anyhow::bail!("{field}.host_dir must not be empty");
        }
        if self.container_dir.trim().is_empty() {
            anyhow::bail!("{field}.container_dir must not be empty");
        }
        validate_template_with_policy(
            &format!("{field}.host_dir"),
            &self.host_dir,
            CONTROL_SOCKET_TEMPLATE_VARS,
            TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
        )?;
        validate_template_with_policy(
            &format!("{field}.container_dir"),
            &self.container_dir,
            CONTROL_SOCKET_TEMPLATE_VARS,
            TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
        )?;
        Ok(())
    }

    pub(super) fn validate_context_templates(
        &self,
        field: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        validate_template_with_context(
            &format!("{field}.host_dir"),
            &self.host_dir,
            CONTROL_SOCKET_TEMPLATE_VARS,
            context_vars.keys(),
        )?;
        validate_template_with_context(
            &format!("{field}.container_dir"),
            &self.container_dir,
            CONTROL_SOCKET_TEMPLATE_VARS,
            context_vars.keys(),
        )
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfigInput {
    #[serde(default, rename = "use")]
    pub use_templates: Vec<String>,
    pub network_enabled: Option<bool>,
    pub preserve_ssh_core_limit: Option<bool>,
    #[serde(default, deserialize_with = "container_resources")]
    pub resources: Option<ContainerResourcesInput>,
    #[serde(default, deserialize_with = "target_vars")]
    pub vars: Option<BTreeMap<String, LaunchVarConfig>>,
    pub image: Option<String>,
    pub mode: Option<TargetMode>,
    pub name: Option<String>,
    pub ephemeral_name: Option<String>,
    pub access: Option<TargetAccessConfigInput>,
    pub workspace: Option<WorkspaceConfigInput>,
    pub runtime: Option<TargetRuntimeConfigInput>,
    pub identity: Option<TargetIdentityConfig>,
    pub container_user: Option<String>,
    pub container_home: Option<PathBuf>,
    #[serde(default)]
    pub container_env: BTreeMap<String, String>,
    #[serde(default)]
    pub session_env: BTreeMap<String, String>,
    #[serde(default)]
    pub session_env_inherit: Vec<String>,
    #[serde(default)]
    pub container_mounts: Vec<ContainerMountConfig>,
    #[serde(default)]
    pub host_socket_exposures: BTreeMap<String, HostSocketExposureConfig>,
    pub stop_when_idle: Option<bool>,
    pub remove_on_stop: Option<bool>,
    pub idle_cleanup: Option<IdleCleanupConfigInput>,
    pub local_ssh: Option<LocalSshConfigInput>,
    pub container_ssh: Option<TargetContainerSshConfig>,
    pub control_sockets: Option<TargetControlSocketsConfig>,
    pub container_bootstrap: Option<TargetContainerBootstrapConfig>,
    #[serde(default)]
    pub lifecycle_steps: Vec<RawLifecycleStep>,
    #[serde(default)]
    pub host_steps: Vec<RawHostStep>,
    #[serde(default)]
    pub container_bootstrap_steps: Vec<RawContainerBootstrapStep>,
    pub container_agent: Option<ContainerAgentConfigInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_profiles: Option<BTreeMap<String, super::StreamProfile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_pty_slots: Option<u16>,
}

impl TargetConfigInput {
    pub(super) fn builtin_defaults() -> Self {
        Self {
            mode: Some(TargetMode::Fixed),
            workspace: Some(WorkspaceConfigInput {
                path: Some(default_workspace_path()),
                container_path: None,
                state_dir: Some(default_workspace_state_dir()),
                cleanup: Some(WorkspaceCleanup::Never),
            }),
            runtime: Some(TargetRuntimeConfigInput {
                extra_run_args: Some(Vec::new()),
            }),
            access: Some(TargetAccessConfigInput {
                method: Some(TargetAccessMethod::Ssh),
            }),
            stop_when_idle: Some(false),
            remove_on_stop: Some(false),
            control_sockets: Some(TargetControlSocketsConfig {
                host_dir: Some(default_control_socket_host_dir()),
                container_dir: Some(default_control_socket_container_dir()),
            }),
            container_bootstrap: Some(TargetContainerBootstrapConfig {
                enabled: Some(false),
                entrypoint: Some(default_bootstrap_entrypoint()),
                agent_program: Some(default_bootstrap_agent_program()),
            }),
            container_agent: Some(ContainerAgentConfigInput {
                start_services_after_post_start_host: None,
                service_catalog: None,
                enabled: Some(true),
                services: Vec::new(),
                ssh_bridge: None,
                control_socket: None,
                idle_cleanup: None,
                access_flow_execution_context: None,
                access_flow_relay: None,
            }),
            container_ssh: Some(TargetContainerSshConfig {
                transfer: Some(TargetContainerSshTransferConfig {
                    sftp: Some(SftpTransferMode::Allow),
                    legacy_scp: Some(LegacyScpTransferMode::Allow),
                }),
            }),
            ..Self::default()
        }
    }

    // A repeated ancestor must never widen a menu or restore a disabled policy.
    pub(super) fn overlay_creation_policy(mut self, later: &Self) -> anyhow::Result<Self> {
        self.network_enabled = later.network_enabled.or(self.network_enabled);
        self.preserve_ssh_core_limit = later
            .preserve_ssh_core_limit
            .or(self.preserve_ssh_core_limit);
        if let Some(resources) = &later.resources {
            self.resources.get_or_insert_default().overlay(resources);
        }
        if let Some(vars) = &later.vars {
            self.vars.get_or_insert_default().extend(vars.clone());
        }
        Ok(self)
    }

    pub(super) fn overlay(mut self, later: &Self) -> anyhow::Result<Self> {
        later.validate_runtime_exec_layer()?;
        if later.access_method() == Some(TargetAccessMethod::RuntimeExec) {
            self.clear_inherited_ssh_access();
        }
        if let Some(image) = &later.image {
            self.image = Some(image.clone());
        }
        if let Some(mode) = later.mode {
            self.mode = Some(mode);
        }
        if let Some(name) = &later.name {
            self.name = Some(name.clone());
        }
        if let Some(ephemeral_name) = &later.ephemeral_name {
            self.ephemeral_name = Some(ephemeral_name.clone());
        }
        if let Some(access) = &later.access {
            self.access = Some(self.access.take().unwrap_or_default().overlay(access));
        }
        if let Some(workspace) = &later.workspace {
            self.workspace = Some(self.workspace.take().unwrap_or_default().overlay(workspace));
        }
        if let Some(runtime) = &later.runtime {
            self.runtime = Some(self.runtime.take().unwrap_or_default().overlay(runtime));
        }
        if let Some(identity) = &later.identity {
            self.identity = Some(overlay_identity(self.identity.take(), identity));
        }
        if let Some(container_user) = &later.container_user {
            self.container_user = Some(container_user.clone());
        }
        if let Some(container_home) = &later.container_home {
            self.container_home = Some(container_home.clone());
        }
        if let Some(slots) = later.owner_pty_slots {
            self.owner_pty_slots = Some(slots);
        }
        if let Some(profiles) = &later.owner_profiles {
            // Profiles are an indivisible grant. Replacing one set cannot keep
            // an inherited command or a broader inherited environment.
            self.owner_profiles = Some(profiles.clone());
        }
        self.container_env.extend(later.container_env.clone());
        self.session_env.extend(later.session_env.clone());
        self.session_env_inherit
            .extend(later.session_env_inherit.clone());
        self.container_mounts.extend(later.container_mounts.clone());
        self.host_socket_exposures
            .extend(later.host_socket_exposures.clone());
        if let Some(stop_when_idle) = later.stop_when_idle {
            self.stop_when_idle = Some(stop_when_idle);
        }
        if let Some(remove_on_stop) = later.remove_on_stop {
            self.remove_on_stop = Some(remove_on_stop);
        }
        if let Some(idle_cleanup) = &later.idle_cleanup {
            self.idle_cleanup = Some(
                self.idle_cleanup
                    .take()
                    .unwrap_or_default()
                    .overlay(idle_cleanup),
            );
        }
        if let Some(local_ssh) = &later.local_ssh {
            self.local_ssh = Some(self.local_ssh.take().unwrap_or_default().overlay(local_ssh));
        }
        if let Some(container_ssh) = &later.container_ssh {
            self.container_ssh = Some(overlay_target_container_ssh(
                self.container_ssh.take(),
                container_ssh,
            ));
        }
        if let Some(control_sockets) = &later.control_sockets {
            self.control_sockets = Some(overlay_control_sockets(
                self.control_sockets.take(),
                control_sockets,
            ));
        }
        if let Some(container_bootstrap) = &later.container_bootstrap {
            self.container_bootstrap = Some(overlay_container_bootstrap(
                self.container_bootstrap.take(),
                container_bootstrap,
            ));
        }
        self.lifecycle_steps = merge_target_step_patches(
            "lifecycle_steps",
            self.lifecycle_steps
                .iter()
                .map(RawLifecycleStep::to_effective_without_inherited)
                .collect::<anyhow::Result<Vec<_>>>()?,
            &later.lifecycle_steps,
            |step| LifecycleStepKey {
                phase: Some(step.phase),
                name: step.name.clone(),
            },
            |step| LifecycleStepKey {
                phase: Some(step.phase),
                name: step.name.clone(),
            },
            RawLifecycleStep::to_effective,
        )?
        .into_iter()
        .map(RawLifecycleStep::from_effective)
        .collect();
        self.host_steps = merge_target_step_patches(
            "host_steps",
            self.host_steps
                .iter()
                .map(RawHostStep::to_effective_without_inherited)
                .collect::<anyhow::Result<Vec<_>>>()?,
            &later.host_steps,
            |step| StepKey {
                name: step.name.clone(),
            },
            |step| StepKey {
                name: step.name.clone(),
            },
            RawHostStep::to_effective,
        )?
        .into_iter()
        .map(RawHostStep::from_effective)
        .collect();
        self.container_bootstrap_steps = merge_target_step_patches(
            "container_bootstrap_steps",
            self.container_bootstrap_steps
                .iter()
                .map(RawContainerBootstrapStep::to_effective)
                .collect::<anyhow::Result<Vec<_>>>()?,
            &later.container_bootstrap_steps,
            |step| StepKey {
                name: step.name.clone(),
            },
            |step| StepKey {
                name: step.name.clone(),
            },
            |step, _| RawContainerBootstrapStep::to_effective(step),
        )?
        .into_iter()
        .map(RawContainerBootstrapStep::from_effective)
        .collect();
        if let Some(container_agent) = &later.container_agent {
            self.container_agent = Some(
                self.container_agent
                    .take()
                    .unwrap_or_default()
                    .overlay(container_agent)?,
            );
        }
        Ok(self)
    }

    fn access_method(&self) -> Option<TargetAccessMethod> {
        self.access.as_ref().and_then(|access| access.method)
    }

    fn clear_inherited_ssh_access(&mut self) {
        self.local_ssh = None;
        if let Some(container_agent) = &mut self.container_agent {
            container_agent.ssh_bridge = None;
            container_agent
                .services
                .retain(|service| !service.is_container_sshd());
        }
    }

    fn validate_runtime_exec_layer(&self) -> anyhow::Result<()> {
        if self.access_method() != Some(TargetAccessMethod::RuntimeExec) {
            return Ok(());
        }
        if self.local_ssh.is_some() {
            anyhow::bail!(
                "access.method = \"runtime_exec\" must not be configured in the same layer as local_ssh"
            );
        }
        if self
            .container_agent
            .as_ref()
            .and_then(|agent| agent.ssh_bridge.as_ref())
            .is_some_and(|bridge| bridge.enabled.unwrap_or(true))
        {
            anyhow::bail!(
                "access.method = \"runtime_exec\" must not be configured in the same layer as enabled container_agent.ssh_bridge"
            );
        }
        if self
            .container_agent
            .as_ref()
            .is_some_and(|agent| agent.services.iter().any(ServiceConfig::is_container_sshd))
        {
            anyhow::bail!(
                "access.method = \"runtime_exec\" must not be configured in the same layer as container_agent service \"container-sshd\""
            );
        }
        Ok(())
    }

    pub(super) fn validate_partial(
        &self,
        target_name: &str,
        kind: ContainerRuntimeType,
    ) -> anyhow::Result<()> {
        for template in &self.use_templates {
            validate_name("target template reference", template)?;
        }
        let empty = BTreeMap::new();
        let vars = self.vars.as_ref().unwrap_or(&empty);
        validate_declarations(target_name, vars)?;
        if let Some(slots) = self.owner_pty_slots {
            anyhow::ensure!(
                slots <= crate::agent_control::MAX_OWNER_PTY_SLOTS,
                "target {target_name:?} owner_pty_slots must be between 0 and {}",
                crate::agent_control::MAX_OWNER_PTY_SLOTS
            );
        }
        if let Some(profiles) = &self.owner_profiles {
            owner::validate_profiles(profiles, kind)
                .with_context(|| format!("target {target_name:?} owner_profiles"))?;
        }
        if let Some(resources) = &self.resources {
            resources
                .validate_partial(kind, vars)
                .with_context(|| format!("target {target_name:?}"))?;
        }
        self.validate_runtime_exec_layer()
            .map_err(|err| anyhow::anyhow!("target {target_name:?} {err}"))?;
        if let Some(image) = &self.image
            && image.trim().is_empty()
        {
            anyhow::bail!("target {target_name:?} image is required");
        }
        if let Some(image) = &self.image {
            validate_image_reference(&format!("target {target_name:?} image"), image)?;
        }
        if let Some(name) = &self.name {
            validate_template_with_policy(
                "target.name",
                name,
                &["image_slug"],
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if let Some(ephemeral_name) = &self.ephemeral_name {
            validate_template_with_policy(
                "target.ephemeral_name",
                ephemeral_name,
                &["image_slug", "session_id"],
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate_partial(target_name)?;
        }
        if let Some(runtime) = &self.runtime {
            runtime.validate_partial(target_name)?;
        }
        if let Some(identity) = &self.identity {
            identity.validate_partial(target_name)?;
        }
        if let Some(container_user) = &self.container_user {
            validate_name("target.container_user", container_user)?;
        }
        if let Some(container_home) = &self.container_home {
            validate_container_home(target_name, container_home)?;
        }
        validate_env_map("target.container_env", &self.container_env)?;
        validate_env_map("target.session_env", &self.session_env)?;
        for key in &self.session_env_inherit {
            validate_env_key(key)?;
        }
        for mount in &self.container_mounts {
            mount.validate()?;
        }
        validate_host_socket_exposures(&self.host_socket_exposures)?;
        if let Some(idle_cleanup) = &self.idle_cleanup {
            idle_cleanup.clone().into_effective()?;
        }
        if let Some(local_ssh) = &self.local_ssh {
            local_ssh.validate_partial()?;
        }
        validate_raw_target_steps(
            target_name,
            "lifecycle_steps",
            &self.lifecycle_steps,
            |step| LifecycleStepKey {
                phase: Some(step.phase),
                name: step.name.clone(),
            },
        )?;
        validate_raw_target_steps(target_name, "host_steps", &self.host_steps, |step| {
            StepKey {
                name: step.name.clone(),
            }
        })?;
        validate_raw_target_steps(
            target_name,
            "container_bootstrap_steps",
            &self.container_bootstrap_steps,
            |step| StepKey {
                name: step.name.clone(),
            },
        )?;
        if let Some(control_sockets) = &self.control_sockets {
            control_sockets.validate(target_name)?;
        }
        if let Some(container_bootstrap) = &self.container_bootstrap {
            container_bootstrap.validate(target_name)?;
        }
        if let Some(container_agent) = &self.container_agent {
            container_agent.validate_partial()?;
        }
        Ok(())
    }

    pub(super) fn validate_context_templates(
        &self,
        field: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        if let Some(name) = &self.name {
            validate_template_with_context(
                &format!("{field}.name"),
                name,
                &["image_slug"],
                context_vars.keys(),
            )?;
        }
        if let Some(ephemeral_name) = &self.ephemeral_name {
            validate_template_with_context(
                &format!("{field}.ephemeral_name"),
                ephemeral_name,
                &["image_slug", "session_id"],
                context_vars.keys(),
            )?;
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate_context_templates(&format!("{field}.workspace"), context_vars)?;
        }
        if let Some(control_sockets) = &self.control_sockets {
            control_sockets
                .validate_context_templates(&format!("{field}.control_sockets"), context_vars)?;
        }
        for (name, exposure) in &self.host_socket_exposures {
            exposure.validate_context_templates(
                &format!("{field}.host_socket_exposures.{name}"),
                context_vars,
            )?;
        }
        Ok(())
    }

    pub(super) fn into_effective(
        self,
        target_name: &str,
        kind: ContainerRuntimeType,
    ) -> anyhow::Result<TargetConfig> {
        let lifecycle_steps = self
            .lifecycle_steps
            .iter()
            .map(RawLifecycleStep::to_effective_without_inherited)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let host_steps = self
            .host_steps
            .iter()
            .map(RawHostStep::to_effective_without_inherited)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let container_bootstrap_steps = self
            .container_bootstrap_steps
            .iter()
            .map(RawContainerBootstrapStep::to_effective)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let container_agent = self.container_agent.unwrap_or_default().into_effective()?;
        Ok(TargetConfig {
            network_enabled: self.network_enabled,
            preserve_ssh_core_limit: self.preserve_ssh_core_limit.unwrap_or(false),
            resources: self
                .resources
                .map(|limits| limits.bind(kind, self.vars.unwrap_or_default()))
                .transpose()
                .with_context(|| format!("target {target_name:?}"))?,
            image: self.image.ok_or_else(|| {
                anyhow::anyhow!("target {target_name:?} image is required after defaults")
            })?,
            mode: self.mode.unwrap_or_default(),
            name: self.name,
            ephemeral_name: self.ephemeral_name,
            workspace: self.workspace.unwrap_or_default().into_effective(),
            runtime: self.runtime.unwrap_or_default().into_effective(),
            access: self.access.unwrap_or_default().into_effective(),
            identity: self.identity,
            container_user: self.container_user,
            container_home: self.container_home,
            container_env: self.container_env,
            session_env: self.session_env,
            session_env_inherit: self.session_env_inherit,
            container_mounts: self.container_mounts,
            host_socket_exposures: self.host_socket_exposures,
            stop_when_idle: self.stop_when_idle.unwrap_or(false),
            remove_on_stop: self.remove_on_stop.unwrap_or(false),
            idle_cleanup: self
                .idle_cleanup
                .map(IdleCleanupConfigInput::into_effective)
                .transpose()?,
            local_ssh: self.local_ssh.map(LocalSshConfigInput::into_effective),
            container_ssh: self
                .container_ssh
                .unwrap_or_default()
                .to_effective_config()?,
            control_sockets: self.control_sockets.unwrap_or_default().to_effective(),
            container_bootstrap: self
                .container_bootstrap
                .unwrap_or_default()
                .to_effective_config(),
            lifecycle_steps,
            host_steps,
            container_bootstrap_steps,
            container_agent,
            owner_profiles: self.owner_profiles,
            owner_pty_slots: self.owner_pty_slots,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preserve_ssh_core_limit: bool,
    // Derived from authored vars and resource slots, exposed only by local discovery.
    #[serde(skip)]
    pub resources: Option<ContainerResources>,
    pub mode: TargetMode,
    pub name: Option<String>,
    pub ephemeral_name: Option<String>,
    pub access: TargetAccessConfig,
    pub workspace: WorkspaceConfig,
    pub runtime: TargetRuntimeConfig,
    pub identity: Option<TargetIdentityConfig>,
    pub container_user: Option<String>,
    pub container_home: Option<PathBuf>,
    #[serde(default)]
    pub container_env: BTreeMap<String, String>,
    #[serde(default)]
    pub session_env: BTreeMap<String, String>,
    #[serde(default)]
    pub session_env_inherit: Vec<String>,
    #[serde(default)]
    pub container_mounts: Vec<ContainerMountConfig>,
    #[serde(default)]
    pub host_socket_exposures: BTreeMap<String, HostSocketExposureConfig>,
    pub stop_when_idle: bool,
    pub remove_on_stop: bool,
    pub idle_cleanup: Option<IdleCleanupConfig>,
    pub local_ssh: Option<LocalSshConfig>,
    pub container_ssh: ContainerSshConfig,
    pub control_sockets: ControlSocketsConfig,
    pub container_bootstrap: ContainerBootstrapConfig,
    pub lifecycle_steps: Vec<LifecycleStep>,
    pub host_steps: Vec<HostStep>,
    pub container_bootstrap_steps: Vec<ContainerBootstrapStep>,
    pub container_agent: ContainerAgentConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_profiles: Option<BTreeMap<String, super::StreamProfile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_pty_slots: Option<u16>,
}

impl TargetConfig {
    pub(crate) fn ssh_backend(&self) -> LocalSshBackend {
        self.local_ssh
            .as_ref()
            .map(|local_ssh| local_ssh.backend)
            .unwrap_or_default()
    }

    pub(crate) fn ssh_endpoint_configured(&self) -> bool {
        if self.access.method != TargetAccessMethod::Ssh {
            return false;
        }
        match self.ssh_backend() {
            LocalSshBackend::Socket => self
                .container_agent
                .ssh_bridge
                .as_ref()
                .is_some_and(|bridge| self.container_agent.enabled && bridge.enabled),
            LocalSshBackend::PublishedPort => true,
        }
    }

    fn preserve_sshd_core_limit(&self) -> bool {
        self.preserve_ssh_core_limit && self.ssh_endpoint_configured()
    }

    /// Include marker-controlled services even when they are currently disabled.
    pub(crate) fn core_limit_services(&self) -> Vec<&str> {
        let preserve_sshd = self.preserve_sshd_core_limit();
        let mut names: Vec<_> = self
            .container_agent
            .services
            .iter()
            .filter(|service| {
                if service.is_container_sshd() {
                    preserve_sshd
                } else {
                    service.preserve_core_limit == Some(true)
                }
            })
            .map(|service| service.name.as_str())
            .collect();
        names.sort_unstable();
        names
    }

    pub fn validate(&self, target_name: &str) -> anyhow::Result<()> {
        if let Some(resources) = &self.resources {
            validate_container_resource_args(resources.kind, &self.runtime.extra_run_args)
                .with_context(|| format!("target {target_name:?} runtime.extra_run_args"))?;
        }
        if self.network_enabled == Some(false) {
            anyhow::ensure!(
                !self
                    .local_ssh
                    .as_ref()
                    .is_some_and(|ssh| ssh.backend == LocalSshBackend::PublishedPort),
                "target {target_name:?} network_enabled = false conflicts with published_port SSH. Use runtime_exec or socket SSH where supported"
            );
            anyhow::ensure!(
                !self
                    .container_agent
                    .access_flow_relay
                    .as_ref()
                    .is_some_and(|relay| relay.routes.iter().any(|route| matches!(
                        route.transport,
                        super::AccessFlowRelayTransport::TlsTcp { .. }
                    ))),
                "target {target_name:?} network_enabled = false conflicts with a tls_tcp relay route"
            );
        }
        if self.image.trim().is_empty() {
            anyhow::bail!("target {target_name:?} image is required");
        }
        validate_image_reference(&format!("target {target_name:?} image"), &self.image)?;
        if let Some(container_user) = &self.container_user {
            validate_name("target.container_user", container_user)?;
        }
        if let Some(container_home) = &self.container_home {
            validate_container_home(target_name, container_home)?;
        }
        if let Some(identity) = &self.identity {
            identity.validate(target_name)?;
        }
        if self.workspace.path.trim().is_empty() {
            anyhow::bail!("target {target_name:?} workspace.path must not be empty");
        }
        validate_template_with_policy(
            "target.workspace.path",
            &self.workspace.path,
            TARGET_WORKSPACE_TEMPLATE_VARS,
            TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
        )?;
        if let Some(container_path) = &self.workspace.container_path {
            if container_path.trim().is_empty() {
                anyhow::bail!("target {target_name:?} workspace.container_path must not be empty");
            }
            validate_workspace_container_path_shape(target_name, container_path)?;
            validate_template_with_policy(
                "target.workspace.container_path",
                container_path,
                WORKSPACE_CONTAINER_PATH_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if self.workspace.state_dir.trim().is_empty() {
            anyhow::bail!("target {target_name:?} workspace.state_dir must not be empty");
        }
        validate_workspace_state_dir_shape(target_name, &self.workspace.state_dir)?;
        validate_template_with_policy(
            "target.workspace.state_dir",
            &self.workspace.state_dir,
            WORKSPACE_STATE_DIR_TEMPLATE_VARS,
            TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
        )?;
        self.runtime.validate(target_name)?;
        validate_env_map("target.container_env", &self.container_env)?;
        validate_env_map("target.session_env", &self.session_env)?;
        let mut inherited_session_env = BTreeSet::new();
        for key in &self.session_env_inherit {
            validate_env_key(key)?;
            if !inherited_session_env.insert(key) {
                anyhow::bail!("target.session_env_inherit contains duplicate key {key:?}");
            }
        }
        for mount in &self.container_mounts {
            mount.validate()?;
        }
        validate_host_socket_exposures(&self.host_socket_exposures)?;
        match self.mode {
            TargetMode::Fixed => {
                if let Some(name) = &self.name {
                    validate_template_with_policy(
                        "target.name",
                        name,
                        &["image_slug"],
                        TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
                    )?;
                } else {
                    anyhow::bail!("fixed target {target_name:?} requires name");
                }
            }
            TargetMode::Ephemeral => {
                if let Some(name) = &self.ephemeral_name {
                    validate_template_with_policy(
                        "target.ephemeral_name",
                        name,
                        &["image_slug", "session_id"],
                        TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
                    )?;
                } else {
                    anyhow::bail!("ephemeral target {target_name:?} requires ephemeral_name");
                }
                if !self.stop_when_idle {
                    anyhow::bail!(
                        "ephemeral target {target_name:?} requires stop_when_idle = true"
                    );
                }
            }
        }
        if self.workspace.cleanup != WorkspaceCleanup::Never {
            if self.mode != TargetMode::Ephemeral {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup requires mode = \"ephemeral\""
                );
            }
            let refs = template::referenced_keys(&self.workspace.path)?;
            if !refs.contains(&"session_id") {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup requires workspace.path to reference {{session_id}}"
                );
            }
            if !Path::new(&self.workspace.path)
                .components()
                .any(|component| component.as_os_str() == "aw-gateway")
            {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup requires workspace.path under an aw-gateway path component"
                );
            }
            let Some(cleanup) = &self.idle_cleanup else {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup requires gateway-owned idle_cleanup"
                );
            };
            if cleanup.owner != IdleCleanupOwner::Gateway
                || cleanup.action != IdleCleanupAction::ExitContainer
            {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup requires gateway-owned exit_container idle_cleanup"
                );
            }
            if !cleanup.preserve_processes.is_empty() {
                anyhow::bail!(
                    "target {target_name:?} workspace.cleanup does not support preserve_processes"
                );
            }
        }
        if let Some(cleanup) = &self.idle_cleanup {
            cleanup.validate()?;
            if cleanup.owner == IdleCleanupOwner::Gateway
                && cleanup.action == IdleCleanupAction::ReapProcesses
            {
                anyhow::bail!(
                    "target {target_name:?} gateway-owned idle cleanup does not support reap_processes"
                );
            }
        }
        if let Some(local_ssh) = &self.local_ssh {
            local_ssh.validate()?;
            if self.container_agent.start_services_after_post_start_host
                && local_ssh.readiness == LocalSshReadiness::SshOnly
            {
                anyhow::bail!(
                    "container_agent.start_services_after_post_start_host cannot be used with local_ssh.readiness = \"ssh_only\""
                );
            }
            if local_ssh.mode == LocalSshMode::Direct {
                if self.access.method != TargetAccessMethod::Ssh {
                    anyhow::bail!(
                        "target {target_name:?} local_ssh.mode = \"direct\" requires access.method = \"ssh\""
                    );
                }
                if self.mode != TargetMode::Fixed {
                    anyhow::bail!(
                        "target {target_name:?} local_ssh.mode = \"direct\" requires mode = \"fixed\""
                    );
                }
                if self.stop_when_idle {
                    anyhow::bail!(
                        "target {target_name:?} local_ssh.mode = \"direct\" cannot be used with stop_when_idle = true"
                    );
                }
                if self.uses_agent_idle_cleanup() {
                    anyhow::bail!(
                        "target {target_name:?} local_ssh.mode = \"direct\" cannot be used with agent-owned idle_cleanup"
                    );
                }
            }
        }
        self.container_agent.validate_gateway()?;
        self.validate_owner()
            .with_context(|| format!("target {target_name:?}"))?;
        self.container_ssh.validate()?;
        if self.preserve_sshd_core_limit() {
            let sshd = self
                .container_agent
                .services
                .iter()
                .find(|service| service.is_container_sshd())
                .with_context(|| format!(
                    "target {target_name:?} preserve_ssh_core_limit requires the container-sshd service for a configured SSH endpoint"
                ))?;
            sshd.validate_core_limit()?;
        }
        if self.access.method == TargetAccessMethod::RuntimeExec {
            if self.owner_profiles.is_none() && self.container_agent.needs_identity_token() {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" does not support container_agent deployment identity bearer consumers"
                );
            }
            if self.local_ssh.is_some() {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" cannot configure local_ssh"
                );
            }
            if self
                .container_agent
                .ssh_bridge
                .as_ref()
                .is_some_and(|bridge| bridge.enabled)
            {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" cannot enable container_agent.ssh_bridge"
                );
            }
            if self
                .container_agent
                .services
                .iter()
                .any(ServiceConfig::is_container_sshd)
            {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" cannot define container_agent service \"container-sshd\""
                );
            }
            if self.container_bootstrap.enabled && !self.container_agent.enabled {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" requires container_agent.enabled = true when container_bootstrap.enabled = true"
                );
            }
            if self.uses_agent_idle_cleanup()
                && (!self.container_agent.enabled
                    || !self
                        .container_agent
                        .control_socket
                        .as_ref()
                        .is_none_or(super::ControlSocketConfig::is_enabled))
            {
                anyhow::bail!(
                    "target {target_name:?} access.method = \"runtime_exec\" with agent-owned idle_cleanup requires container_agent.enabled = true and container_agent.control_socket to be enabled"
                );
            }
        }
        self.control_sockets.validate("target.control_sockets")?;
        self.container_bootstrap.validate()?;
        for step in &self.lifecycle_steps {
            step.validate("target.lifecycle_steps")?;
        }
        for step in &self.host_steps {
            step.validate("target.host_steps")?;
        }
        for step in &self.container_bootstrap_steps {
            step.validate()?;
        }
        self.validate_identity_token_environment_boundaries()?;
        Ok(())
    }

    pub(crate) fn validate_identity_token_environment_boundaries(&self) -> anyhow::Result<()> {
        if let Some(source) = self.container_agent.access_flow_presentation_source() {
            if self.container_env.contains_key(source) {
                anyhow::bail!(
                    "target.container_env cannot define the access flow presentation source"
                );
            }
            if self.session_env.contains_key(source)
                || self.session_env_inherit.iter().any(|name| name == source)
            {
                anyhow::bail!(
                    "target session environment cannot contain the access flow presentation source"
                );
            }
        }
        if self.container_agent.needs_identity_token() {
            if self.container_env.contains_key("AW_IDENTITY_TOKEN") {
                anyhow::bail!(
                    "target.container_env cannot define the deployment identity token environment"
                );
            }
            if self.session_env.contains_key("AW_IDENTITY_TOKEN")
                || self
                    .session_env_inherit
                    .iter()
                    .any(|name| name == "AW_IDENTITY_TOKEN")
            {
                anyhow::bail!(
                    "target session environment cannot contain the deployment identity token environment"
                );
            }
        }
        Ok(())
    }

    pub fn container_name(&self, session_id: Option<&str>) -> anyhow::Result<String> {
        self.container_name_with_context(session_id, &RuntimeContext::empty())
    }

    pub fn container_name_with_context(
        &self,
        session_id: Option<&str>,
        context: &RuntimeContext,
    ) -> anyhow::Result<String> {
        let mut vars = BTreeMap::new();
        vars.insert("image_slug".into(), template::image_slug(&self.image));
        if let Some(session_id) = session_id {
            vars.insert("session_id".into(), session_id.to_string());
        }
        context.insert_template_vars(&mut vars);
        let pattern = match self.mode {
            TargetMode::Fixed => self.name.as_deref().unwrap_or("{image_slug}"),
            TargetMode::Ephemeral => self
                .ephemeral_name
                .as_deref()
                .unwrap_or(DEFAULT_EPHEMERAL_NAME_PATTERN),
        };
        let rendered = template::render(pattern, &vars)?;
        validate_container_name(&rendered)?;
        Ok(rendered)
    }

    pub(super) fn validate_context_templates(
        &self,
        target_name: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        let field = format!("target {target_name:?}");
        if let Some(name) = &self.name {
            validate_template_with_context(
                &format!("{field}.name"),
                name,
                &["image_slug"],
                context_vars.keys(),
            )?;
        }
        if let Some(ephemeral_name) = &self.ephemeral_name {
            validate_template_with_context(
                &format!("{field}.ephemeral_name"),
                ephemeral_name,
                &["image_slug", "session_id"],
                context_vars.keys(),
            )?;
        }
        validate_template_with_context(
            &format!("{field}.workspace.path"),
            &self.workspace.path,
            TARGET_WORKSPACE_TEMPLATE_VARS,
            context_vars.keys(),
        )?;
        if let Some(container_path) = &self.workspace.container_path {
            validate_template_with_context(
                &format!("{field}.workspace.container_path"),
                container_path,
                WORKSPACE_CONTAINER_PATH_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        validate_template_with_context(
            &format!("{field}.workspace.state_dir"),
            &self.workspace.state_dir,
            WORKSPACE_STATE_DIR_TEMPLATE_VARS,
            context_vars.keys(),
        )?;
        self.control_sockets
            .validate_context_templates(&format!("{field}.control_sockets"), context_vars)?;
        Ok(())
    }

    pub(crate) fn uses_agent_idle_cleanup(&self) -> bool {
        self.effective_agent_idle_cleanup().is_some()
    }

    fn effective_agent_idle_cleanup(&self) -> Option<&IdleCleanupConfig> {
        if let Some(cleanup) = &self.idle_cleanup {
            return is_active_agent_idle_cleanup(cleanup).then_some(cleanup);
        }
        self.container_agent
            .idle_cleanup
            .as_ref()
            .filter(|cleanup| is_active_agent_idle_cleanup(cleanup))
    }
}

fn is_active_agent_idle_cleanup(cleanup: &IdleCleanupConfig) -> bool {
    cleanup.owner == IdleCleanupOwner::Agent && cleanup.action != IdleCleanupAction::None
}

fn validate_container_home(target_name: &str, container_home: &Path) -> anyhow::Result<()> {
    let value = container_home.display().to_string();
    validate_template("target.container_home", &value, IDENTITY_TEMPLATE_VARS)?;

    let mut vars = template::Vars::new();
    vars.insert("user".into(), "user".into());
    vars.insert("uid".into(), "1000".into());
    vars.insert("gid".into(), "1000".into());
    vars.insert("home".into(), "/home/user".into());
    let rendered = template::render(&value, &vars)?;
    if !Path::new(&rendered).is_absolute() {
        anyhow::bail!("target {target_name:?} container_home must render to an absolute path");
    }

    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetControlSocketsConfig {
    pub host_dir: Option<String>,
    pub container_dir: Option<String>,
}

impl TargetControlSocketsConfig {
    fn validate(&self, target_name: &str) -> anyhow::Result<()> {
        if let Some(host_dir) = &self.host_dir {
            if host_dir.trim().is_empty() {
                anyhow::bail!("target {target_name:?} control_sockets.host_dir must not be empty");
            }
            validate_template_with_policy(
                "target.control_sockets.host_dir",
                host_dir,
                CONTROL_SOCKET_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        if let Some(container_dir) = &self.container_dir {
            if container_dir.trim().is_empty() {
                anyhow::bail!(
                    "target {target_name:?} control_sockets.container_dir must not be empty"
                );
            }
            validate_template_with_policy(
                "target.control_sockets.container_dir",
                container_dir,
                CONTROL_SOCKET_TEMPLATE_VARS,
                TemplatePolicy::ALLOW_UNBOUND_CONTEXT_PREFIX,
            )?;
        }
        Ok(())
    }

    pub(super) fn validate_context_templates(
        &self,
        field: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        if let Some(host_dir) = &self.host_dir {
            validate_template_with_context(
                &format!("{field}.host_dir"),
                host_dir,
                CONTROL_SOCKET_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        if let Some(container_dir) = &self.container_dir {
            validate_template_with_context(
                &format!("{field}.container_dir"),
                container_dir,
                CONTROL_SOCKET_TEMPLATE_VARS,
                context_vars.keys(),
            )?;
        }
        Ok(())
    }

    pub(super) fn overlay(mut self, later: &Self) -> Self {
        if let Some(host_dir) = &later.host_dir {
            self.host_dir = Some(host_dir.clone());
        }
        if let Some(container_dir) = &later.container_dir {
            self.container_dir = Some(container_dir.clone());
        }
        self
    }

    fn to_effective(&self) -> ControlSocketsConfig {
        ControlSocketsConfig {
            host_dir: self
                .host_dir
                .clone()
                .unwrap_or_else(default_control_socket_host_dir),
            container_dir: self
                .container_dir
                .clone()
                .unwrap_or_else(default_control_socket_container_dir),
        }
    }
}

fn overlay_control_sockets(
    current: Option<TargetControlSocketsConfig>,
    later: &TargetControlSocketsConfig,
) -> TargetControlSocketsConfig {
    current.unwrap_or_default().overlay(later)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetContainerBootstrapConfig {
    pub enabled: Option<bool>,
    pub entrypoint: Option<String>,
    pub agent_program: Option<String>,
}

impl TargetContainerBootstrapConfig {
    fn validate(&self, target_name: &str) -> anyhow::Result<()> {
        if let Some(entrypoint) = &self.entrypoint {
            if entrypoint.trim().is_empty() {
                anyhow::bail!(
                    "target {target_name:?} container_bootstrap.entrypoint must not be empty"
                );
            }
            validate_template(
                "target.container_bootstrap.entrypoint",
                entrypoint,
                GATEWAY_TEMPLATE_VARS_NO_PID,
            )?;
        }
        if let Some(agent_program) = &self.agent_program {
            if agent_program.trim().is_empty() {
                anyhow::bail!(
                    "target {target_name:?} container_bootstrap.agent_program must not be empty"
                );
            }
            validate_template(
                "target.container_bootstrap.agent_program",
                agent_program,
                GATEWAY_TEMPLATE_VARS_NO_PID,
            )?;
        }
        Ok(())
    }

    fn overlay(mut self, later: &Self) -> Self {
        if let Some(enabled) = later.enabled {
            self.enabled = Some(enabled);
        }
        if let Some(entrypoint) = &later.entrypoint {
            self.entrypoint = Some(entrypoint.clone());
        }
        if let Some(agent_program) = &later.agent_program {
            self.agent_program = Some(agent_program.clone());
        }
        self
    }

    fn to_effective_config(&self) -> ContainerBootstrapConfig {
        ContainerBootstrapConfig {
            enabled: self.enabled.unwrap_or(false),
            entrypoint: self
                .entrypoint
                .clone()
                .unwrap_or_else(default_bootstrap_entrypoint),
            agent_program: self
                .agent_program
                .clone()
                .unwrap_or_else(default_bootstrap_agent_program),
        }
    }
}

fn overlay_container_bootstrap(
    current: Option<TargetContainerBootstrapConfig>,
    later: &TargetContainerBootstrapConfig,
) -> TargetContainerBootstrapConfig {
    current.unwrap_or_default().overlay(later)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRuntimeConfig {
    #[serde(default)]
    pub extra_run_args: Vec<String>,
}

impl TargetRuntimeConfig {
    fn validate(&self, target_name: &str) -> anyhow::Result<()> {
        for arg in &self.extra_run_args {
            if arg.is_empty() {
                anyhow::bail!(
                    "target {target_name:?} runtime.extra_run_args must not contain empty arguments"
                );
            }
            validate_template(
                "target.runtime.extra_run_args",
                arg,
                GATEWAY_TEMPLATE_VARS_NO_PID,
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRuntimeConfigInput {
    pub extra_run_args: Option<Vec<String>>,
}

impl TargetRuntimeConfigInput {
    fn overlay(mut self, later: &Self) -> Self {
        if let Some(extra_run_args) = &later.extra_run_args {
            self.extra_run_args = Some(extra_run_args.clone());
        }
        self
    }

    fn into_effective(self) -> TargetRuntimeConfig {
        TargetRuntimeConfig {
            extra_run_args: self.extra_run_args.unwrap_or_default(),
        }
    }

    fn validate_partial(&self, target_name: &str) -> anyhow::Result<()> {
        if let Some(extra_run_args) = &self.extra_run_args {
            TargetRuntimeConfig {
                extra_run_args: extra_run_args.clone(),
            }
            .validate(target_name)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetIdentityConfig {
    pub bootstrap_user: Option<String>,
    pub session_user: Option<String>,
    pub session_uid: Option<String>,
    pub session_gid: Option<String>,
    pub session_home: Option<String>,
    pub session_shell: Option<String>,
}

impl TargetIdentityConfig {
    fn validate(&self, target_name: &str) -> anyhow::Result<()> {
        self.validate_partial(target_name)?;
        if let Some(session_user) = &self.session_user
            && !session_user.contains('{')
            && (self.session_uid.is_none() || self.session_gid.is_none())
        {
            anyhow::bail!(
                "target {target_name:?} identity with literal session_user requires explicit session_uid and session_gid"
            );
        }
        Ok(())
    }

    fn validate_partial(&self, target_name: &str) -> anyhow::Result<()> {
        for (field, value) in [
            ("bootstrap_user", &self.bootstrap_user),
            ("session_user", &self.session_user),
            ("session_uid", &self.session_uid),
            ("session_gid", &self.session_gid),
            ("session_home", &self.session_home),
            ("session_shell", &self.session_shell),
        ]
        .into_iter()
        .filter_map(|(field, value)| value.as_ref().map(|value| (field, value)))
        {
            if value.trim().is_empty() {
                anyhow::bail!("target {target_name:?} identity.{field} must not be empty");
            }
            validate_template(
                &format!("target.identity.{field}"),
                value,
                IDENTITY_TEMPLATE_VARS,
            )?;
        }
        Ok(())
    }
}

fn overlay_identity(
    current: Option<TargetIdentityConfig>,
    later: &TargetIdentityConfig,
) -> TargetIdentityConfig {
    let mut identity = current.unwrap_or_default();
    if let Some(value) = &later.bootstrap_user {
        identity.bootstrap_user = Some(value.clone());
    }
    if let Some(value) = &later.session_user {
        identity.session_user = Some(value.clone());
    }
    if let Some(value) = &later.session_uid {
        identity.session_uid = Some(value.clone());
    }
    if let Some(value) = &later.session_gid {
        identity.session_gid = Some(value.clone());
    }
    if let Some(value) = &later.session_home {
        identity.session_home = Some(value.clone());
    }
    if let Some(value) = &later.session_shell {
        identity.session_shell = Some(value.clone());
    }
    identity
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetMode {
    #[default]
    Fixed,
    Ephemeral,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCleanup {
    #[default]
    Never,
    Success,
    Always,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerMountConfig {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub mode: ContainerMountMode,
    #[serde(default)]
    pub selinux_relabel: Option<SelinuxRelabel>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSocketExposureConfig {
    pub host_path: String,
    pub container_path: String,
    #[serde(default = "default_host_socket_readiness_user")]
    pub user: String,
    pub selinux_relabel: SelinuxRelabel,
}

fn default_host_socket_readiness_user() -> String {
    "root".into()
}

impl HostSocketExposureConfig {
    fn validate(&self, name: &str) -> anyhow::Result<()> {
        for (field, value) in [
            ("host_path", self.host_path.as_str()),
            ("container_path", self.container_path.as_str()),
        ] {
            if value.trim().is_empty() {
                anyhow::bail!("host_socket_exposures.{name}.{field} must not be empty");
            }
            if value.contains(':') || value.contains(',') {
                anyhow::bail!("host_socket_exposures.{name}.{field} must not contain ':' or ','");
            }
            validate_template(
                &format!("host_socket_exposures.{name}.{field}"),
                value,
                GATEWAY_TEMPLATE_VARS_NO_PID,
            )?;
        }
        if self.user.trim().is_empty() || self.user.contains(':') || self.user.contains(',') {
            anyhow::bail!("host_socket_exposures.{name}.user must name one container user");
        }
        validate_template(
            &format!("host_socket_exposures.{name}.user"),
            &self.user,
            GATEWAY_TEMPLATE_VARS_NO_PID,
        )?;
        validate_static_container_socket_path(name, &self.container_path)?;
        Ok(())
    }

    fn validate_context_templates(
        &self,
        field: &str,
        context_vars: &BTreeMap<String, ContextVarConfig>,
    ) -> anyhow::Result<()> {
        validate_template_with_context(
            &format!("{field}.host_path"),
            &self.host_path,
            GATEWAY_TEMPLATE_VARS_NO_PID,
            context_vars.keys(),
        )?;
        validate_template_with_context(
            &format!("{field}.container_path"),
            &self.container_path,
            GATEWAY_TEMPLATE_VARS_NO_PID,
            context_vars.keys(),
        )?;
        validate_template_with_context(
            &format!("{field}.user"),
            &self.user,
            GATEWAY_TEMPLATE_VARS_NO_PID,
            context_vars.keys(),
        )
    }
}

fn validate_host_socket_exposures(
    exposures: &BTreeMap<String, HostSocketExposureConfig>,
) -> anyhow::Result<()> {
    let mut host_paths = BTreeMap::<&str, &str>::new();
    let mut container_paths = BTreeMap::<&str, &str>::new();
    for (name, exposure) in exposures {
        validate_name("host socket exposure", name)?;
        exposure.validate(name)?;
        if let Some(existing) = host_paths.insert(&exposure.host_path, name) {
            anyhow::bail!(
                "host_socket_exposures.{name}.host_path duplicates host_socket_exposures.{existing}.host_path"
            );
        }
        if let Some(existing) = container_paths.insert(&exposure.container_path, name) {
            anyhow::bail!(
                "host_socket_exposures.{name}.container_path duplicates host_socket_exposures.{existing}.container_path"
            );
        }
    }
    Ok(())
}

fn validate_static_container_socket_path(name: &str, value: &str) -> anyhow::Result<()> {
    let references = template::referenced_keys(value)?;
    let normalized = if let Some(rest) = value.strip_prefix('/') {
        !rest.is_empty()
            && !rest
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
    } else if !references.is_empty() && value.starts_with('{') {
        value.find('}').is_some_and(|end| {
            let leading_key = &value[1..end];
            let suffix = &value[end + 1..];
            leading_container_path_template_can_be_absolute(leading_key)
                && (suffix.is_empty()
                    || suffix.strip_prefix('/').is_some_and(|rest| {
                        !rest.is_empty()
                            && !rest
                                .split('/')
                                .any(|part| part.is_empty() || part == "." || part == "..")
                    }))
        })
    } else {
        false
    };
    if !normalized {
        anyhow::bail!(
            "host_socket_exposures.{name}.container_path must be a normalized absolute non-root path"
        );
    }
    Ok(())
}

fn leading_container_path_template_can_be_absolute(key: &str) -> bool {
    matches!(
        key,
        "container_home"
            | "container_state_dir_in_container"
            | "home"
            | "workspace"
            | "state"
            | "state_dir"
            | "container_state_dir"
    ) || key.starts_with("var.")
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SelinuxRelabel {
    None,
    Shared,
    Private,
}

impl ContainerMountConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.source.trim().is_empty() {
            anyhow::bail!("container_mounts source must not be empty");
        }
        if self.target.trim().is_empty() {
            anyhow::bail!("container_mounts target must not be empty");
        }
        validate_template(
            "container_mounts.source",
            &self.source,
            GATEWAY_TEMPLATE_VARS_NO_PID,
        )?;
        validate_template(
            "container_mounts.target",
            &self.target,
            GATEWAY_TEMPLATE_VARS_NO_PID,
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContainerMountMode {
    #[default]
    Ro,
    Rw,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerBootstrapConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bootstrap_entrypoint")]
    pub entrypoint: String,
    #[serde(default = "default_bootstrap_agent_program")]
    pub agent_program: String,
}

impl Default for ContainerBootstrapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            entrypoint: default_bootstrap_entrypoint(),
            agent_program: default_bootstrap_agent_program(),
        }
    }
}

impl ContainerBootstrapConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.entrypoint.trim().is_empty() {
            anyhow::bail!("container_bootstrap.entrypoint must not be empty");
        }
        if self.agent_program.trim().is_empty() {
            anyhow::bail!("container_bootstrap.agent_program must not be empty");
        }
        validate_template(
            "container_bootstrap.entrypoint",
            &self.entrypoint,
            GATEWAY_TEMPLATE_VARS_NO_PID,
        )?;
        validate_template(
            "container_bootstrap.agent_program",
            &self.agent_program,
            GATEWAY_TEMPLATE_VARS_NO_PID,
        )?;
        Ok(())
    }
}
