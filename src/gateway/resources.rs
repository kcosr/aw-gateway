//! Admission for an engine instance, under the existing lifecycle lock.
//! The label records the choice. Inspect provides independent native evidence.
use super::Runtime;
use super::lifecycle::ContainerReadinessPlan;
use super::ops::resolve_target_vars;
use crate::config::{
    CONTAINER_CORE_SERVICES_LABEL, CONTAINER_NETWORK_LABEL, CONTAINER_RESOURCE_LABEL as LABEL,
    ContainerLimits, ContainerResources, ContainerRuntimeType, validate_container_resource_args,
    validate_target_var_name,
};
use crate::runtime::ContainerInspect;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;

#[cfg(test)]
mod tests;

const RESTORE: &str =
    "restore the original settings to copy data out, or remove and recreate the container";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Selection {
    limits: ContainerLimits,
    cpu: Option<String>,
    memory: Option<String>,
}

impl Selection {
    fn resolve(policy: &ContainerResources, supplied: &BTreeMap<String, String>) -> Result<Self> {
        let values = resolve_target_vars(&policy.vars, supplied).map_err(|name| {
            anyhow::anyhow!(
                "missing or invalid target variable {name:?}. Use local up --var and see aw-gateway targets --json"
            )
        })?;
        let bindings = policy.bindings();
        Ok(Self {
            limits: policy.selection(&values)?,
            cpu: bindings.cpu_limit,
            memory: bindings.memory_limit_mib,
        })
    }

    fn values(&self) -> BTreeMap<String, String> {
        let public = self.limits.public();
        [(&self.cpu, "cpu_limit"), (&self.memory, "memory_limit_mib")]
            .into_iter()
            .filter_map(|(name, field)| {
                name.as_ref()
                    .map(|n| (n.clone(), public[field].to_string()))
            })
            .collect()
    }

    fn permitted(&self, policy: &ContainerResources) -> bool {
        Self::resolve(policy, &self.values()).is_ok_and(|current| current == *self)
    }

    fn label(&self) -> String {
        let number = |n: Option<u32>| n.map_or_else(|| "-".to_owned(), |v| v.to_string());
        format!(
            "1:{}:{}:{}:{}",
            number(self.limits.cpu_limit_milli),
            number(self.limits.memory_limit_mib),
            self.cpu.as_deref().unwrap_or("-"),
            self.memory.as_deref().unwrap_or("-")
        )
    }

    // Never put the label or any of its unvalidated fields in a diagnostic.
    fn parse(kind: ContainerRuntimeType, label: &str) -> Option<Self> {
        fn number(field: &str) -> Option<Option<u32>> {
            if field == "-" {
                Some(None)
            } else {
                Some(Some(field.parse().ok()?))
            }
        }
        fn binding(name: &str, limit: Option<u32>) -> Option<Option<String>> {
            if name == "-" {
                return Some(None);
            }
            limit?;
            validate_target_var_name(name).ok()?;
            Some(Some(name.into()))
        }
        let mut parts = label.split(':');
        if parts.next()? != "1" {
            return None;
        }
        let limits = ContainerLimits {
            cpu_limit_milli: number(parts.next()?)?,
            memory_limit_mib: number(parts.next()?)?,
        };
        limits.validate(kind).ok()?;
        let cpu = binding(parts.next()?, limits.cpu_limit_milli)?;
        let memory = binding(parts.next()?, limits.memory_limit_mib)?;
        if parts.next().is_some() || (cpu.is_some() && cpu == memory) {
            return None;
        }
        let stored = Self {
            limits,
            cpu,
            memory,
        };
        (stored.label() == label).then_some(stored)
    }

    fn existing(
        policy: &ContainerResources,
        current: &ContainerInspect,
        kind: ContainerRuntimeType,
        supplied: Option<&BTreeMap<String, String>>,
    ) -> Result<Self> {
        let selection = current
            .config
            .labels
            .get(LABEL)
            .and_then(|s| Selection::parse(kind, s))
            .with_context(|| format!("missing or invalid container resource record. {RESTORE}"))?;
        ensure!(
            selection.permitted(policy),
            "container resource policy changed. {RESTORE}"
        );
        if let Some(vars) = supplied.filter(|values| !values.is_empty()) {
            let chosen = selection.values();
            for (name, value) in vars {
                ensure!(
                    chosen.get(name) == Some(value),
                    "target variable {name:?} conflicts with the recorded choice. Check status --json or use a new container"
                );
            }
        }
        selection.verify(current)?;
        Ok(selection)
    }

    pub(super) fn apply(
        &self,
        runtime: &Runtime,
        labels: &mut BTreeMap<String, String>,
        args: &mut Vec<String>,
    ) {
        labels.insert(LABEL.into(), self.label());
        args.extend(runtime.container_runtime.resource_args(self.limits));
    }

    pub(super) fn verify(&self, inspect: &ContainerInspect) -> Result<()> {
        ensure!(
            inspect.config.labels.get(LABEL) == Some(&self.label()),
            "container resource record missing or changed. Inspect the instance before using remove"
        );
        inspect.verify_resources(self.limits).context(
            "container resource limits could not be verified. Check engine support and save any needed files before using remove"
        )
    }
}

// The engine retains entrypoint arguments across stop/start. Record the same
// selection in a comma-free label so text inventory can parse it unambiguously.
#[derive(Debug)]
pub(super) struct CoreServices {
    pub(super) names: String,
    pub(super) digest: String,
}

impl CoreServices {
    pub(super) fn for_target(target: &crate::config::TargetConfig) -> Option<Self> {
        let names = target.core_limit_services().join(",");
        if names.is_empty() {
            return None;
        }
        let digest = format!("{:x}", Sha256::digest(names.as_bytes()));
        Some(Self { names, digest })
    }
}

#[derive(Debug)]
pub(super) struct Admission {
    selection: Option<Selection>,
    instance: Option<String>,
    running: bool,
}

// A second admission refusal must release only this caller's marker. It
// acquired no guest and must not trigger idle or workspace cleanup.
#[derive(Debug)]
pub(super) struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("container admission recheck failed")
    }
}

impl Runtime {
    pub(super) fn verify_core_services(&self, inspect: &ContainerInspect) -> Result<()> {
        let expected = self.core_services.as_ref().map(|services| &services.digest);
        ensure!(
            inspect.config.labels.get(CONTAINER_CORE_SERVICES_LABEL) == expected,
            "different core limit service selection (preserve_ssh_core_limit or preserve_core_limit). {RESTORE}"
        );
        Ok(())
    }

    pub(super) fn verify_network(&self, inspect: &ContainerInspect) -> Result<()> {
        if let Some(enabled) = self.target.network_enabled {
            ensure!(
                inspect.config.labels.get(CONTAINER_NETWORK_LABEL) == Some(&enabled.to_string()),
                "missing or different container network_enabled record. {RESTORE}"
            );
            ensure!(
                inspect.observed_network == Some(enabled),
                "cannot verify network_enabled = {enabled} against the container network configuration. Check engine support. {RESTORE}"
            );
        }
        Ok(())
    }

    /// Called before a marker is created. Commands that implicitly start
    /// containers pass no assertions, so a required input can still be
    /// satisfied by a running or stopped instance.
    pub(super) async fn admit_container(&self) -> Result<Option<Admission>> {
        let policy = self.target.resources.as_ref();
        if policy.is_none()
            && self.target.network_enabled.is_none()
            && self.core_services.is_none()
            && self.target.owner_profiles.is_none()
        {
            return Ok(None);
        }
        let engine = &self.container_runtime;
        let inspected = engine
            .inspect_instance(&self.identity.container_name)
            .await?;
        // An owner always creates a new instance under the lifecycle lock.
        // Recheck absence after host preparation through Admission::recheck.
        ensure!(
            self.target.owner_profiles.is_none() || inspected.is_none(),
            "owner requires a fresh container. Remove or reconcile the existing session first"
        );
        let plan = super::readiness_plan(inspected)?;
        let running = matches!(&plan, ContainerReadinessPlan::ReuseRunning(_));
        let supplied = self.local_resource_vars.as_ref();
        let (selection, instance) = match plan {
            ContainerReadinessPlan::CreateMissing => {
                let selection = policy
                    .map(|p| Selection::resolve(p, supplied.unwrap_or(&BTreeMap::new())))
                    .transpose()?;
                let args = self.render_extra_run_args()?;
                if selection.is_some() {
                    validate_container_resource_args(engine.kind(), &args)?;
                }
                (selection, None)
            }
            ContainerReadinessPlan::StartStopped(current)
            | ContainerReadinessPlan::ReuseRunning(current) => {
                self.validate_labels(&current)?;
                self.verify_network(&current)?;
                self.verify_core_services(&current)?;
                let selection = policy
                    .map(|p| Selection::existing(p, &current, engine.kind(), supplied))
                    .transpose()?;
                (selection, Some(current.id))
            }
        };
        if !running && let Some(selection) = &selection {
            engine.validate_resource_support(selection.limits).await?;
        }
        Ok(Some(Admission {
            selection,
            instance,
            running,
        }))
    }

    pub(super) async fn readiness_after_preparation(
        &self,
        admission: Option<Admission>,
    ) -> Result<(ContainerReadinessPlan, Option<Selection>)> {
        let engine = &self.container_runtime;
        let inspect = engine
            .inspect_instance(&self.identity.container_name)
            .await
            .and_then(super::readiness_plan);
        let Some(admission) = admission else {
            // Even a target without policies may still have an old grant.
            let plan = inspect?;
            if let ContainerReadinessPlan::StartStopped(current)
            | ContainerReadinessPlan::ReuseRunning(current) = &plan
            {
                self.verify_core_services(current).context(Refused)?;
            }
            return Ok((plan, None));
        };
        // Add context so dispatch can still classify the underlying engine error.
        let plan = inspect.context(Refused)?;
        admission.recheck(self, &plan).await.context(Refused)?;
        Ok((plan, admission.selection))
    }
}

impl Admission {
    async fn recheck(&self, runtime: &Runtime, plan: &ContainerReadinessPlan) -> Result<()> {
        let changed = "container changed during admission. Retry the operation";
        match plan {
            ContainerReadinessPlan::CreateMissing => ensure!(self.instance.is_none(), changed),
            ContainerReadinessPlan::StartStopped(current)
            | ContainerReadinessPlan::ReuseRunning(current) => {
                ensure!(self.instance.as_ref() == Some(&current.id), changed);
                runtime.validate_labels(current)?;
                runtime.verify_network(current)?;
                runtime.verify_core_services(current)?;
                let Some(selection) = &self.selection else {
                    return Ok(());
                };
                selection.verify(current)?;
                if self.running && !current.state.running {
                    // An agent can stop the container independently of Gateway's lock.
                    runtime
                        .container_runtime
                        .validate_resource_support(selection.limits)
                        .await?;
                }
            }
        }
        Ok(())
    }
}

/// Only local CLI responses include this projection. A broken record does
/// not prevent status, stop, removal or reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resources: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_vars: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resource_error: Option<&'static str>,
}

impl Report {
    pub(super) fn from_labels(
        kind: ContainerRuntimeType,
        labels: &BTreeMap<String, String>,
        policy: Option<&ContainerResources>,
        inspect: Option<&ContainerInspect>,
    ) -> Option<Box<Self>> {
        let label = labels.get(LABEL);
        if label.is_none() && policy.is_none() {
            return None;
        }
        let stored = label.and_then(|raw| Selection::parse(kind, raw));
        let resource_error = match &stored {
            None if label.is_none() => Some("missing_record"),
            None => Some("invalid_record"),
            Some(s) if inspect.is_some_and(|i| i.verify_resources(s.limits).is_err()) => {
                Some("limit_mismatch")
            }
            Some(s) if inspect.is_some() && policy.is_some_and(|p| !s.permitted(p)) => {
                Some("policy_changed")
            }
            Some(_) => None,
        };
        Some(Box::new(Self {
            resources: stored.as_ref().map(|s| s.limits.public()),
            target_vars: stored.as_ref().map(Selection::values),
            resource_error,
        }))
    }
}
