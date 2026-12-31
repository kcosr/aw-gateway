//! Container engines accept limits, independently, with no request slots.
use super::{Dimension, ResourceBindings, Slot, SlotInput, validate_menu};
use crate::config::{ContainerRuntimeType, LaunchVarConfig};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContainerLimits {
    pub cpu_limit_milli: Option<u32>,
    pub memory_limit_mib: Option<u32>,
}

impl ContainerLimits {
    pub fn public(&self) -> Value {
        json!({
            "cpu_limit": self.cpu_limit_milli.map(|m| Dimension::Cpu.public(m)),
            "memory_limit_mib": self.memory_limit_mib,
        })
    }

    pub fn validate(&self, kind: ContainerRuntimeType) -> Result<()> {
        ensure!(
            self.cpu_limit_milli.is_some() || self.memory_limit_mib.is_some(),
            "container resources require cpu_limit or memory_limit_mib"
        );
        if let Some(cpu) = self.cpu_limit_milli {
            check_runtime(kind, Dimension::Cpu, Dimension::Cpu.check(cpu)?)?;
        }
        if let Some(memory) = self.memory_limit_mib {
            check_runtime(kind, Dimension::Memory, Dimension::Memory.check(memory)?)?;
        }
        Ok(())
    }
}

fn check_runtime(kind: ContainerRuntimeType, dim: Dimension, value: u32) -> Result<()> {
    if kind == ContainerRuntimeType::AppleContainer {
        match dim {
            Dimension::Cpu => ensure!(
                value.is_multiple_of(1000),
                "apple_container requires whole cores for cpu_limit"
            ),
            Dimension::Memory => ensure!(
                value >= 200,
                "apple_container requires memory_limit_mib of at least 200"
            ),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerResourcesInput {
    cpu_limit: Option<SlotInput>,
    memory_limit_mib: Option<SlotInput>,
}

pub(in crate::config) fn container_resources<'de, D>(
    deserializer: D,
) -> Result<Option<ContainerResourcesInput>, D::Error>
where
    D: Deserializer<'de>,
{
    let table = toml::Table::deserialize(deserializer)?;
    if table.is_empty() {
        return Err(de::Error::custom(
            "container resources require cpu_limit or memory_limit_mib",
        ));
    }
    table.try_into().map(Some).map_err(de::Error::custom)
}

impl ContainerResourcesInput {
    pub(in crate::config) fn overlay(&mut self, later: &Self) {
        self.cpu_limit = later.cpu_limit.clone().or(self.cpu_limit.take());
        self.memory_limit_mib = later
            .memory_limit_mib
            .clone()
            .or(self.memory_limit_mib.take());
    }

    pub(in crate::config) fn validate_partial(
        &self,
        kind: ContainerRuntimeType,
        vars: &BTreeMap<String, LaunchVarConfig>,
    ) -> Result<()> {
        if let (Some(SlotInput::Reference(cpu)), Some(SlotInput::Reference(memory))) =
            (&self.cpu_limit, &self.memory_limit_mib)
        {
            ensure!(cpu != memory, "a variable cannot bind both CPU and memory");
        }
        for (field, input, dim) in [
            ("resources.cpu_limit", &self.cpu_limit, Dimension::Cpu),
            (
                "resources.memory_limit_mib",
                &self.memory_limit_mib,
                Dimension::Memory,
            ),
        ] {
            if let Some(input) = input
                && input
                    .reference()
                    .context(field)?
                    .is_none_or(|name| vars.contains_key(name))
            {
                input
                    .bind_checked(dim, vars, |value| check_runtime(kind, dim, value))
                    .context(field)?;
            }
        }
        Ok(())
    }

    pub(in crate::config) fn bind(
        self,
        kind: ContainerRuntimeType,
        vars: BTreeMap<String, LaunchVarConfig>,
    ) -> Result<ContainerResources> {
        let bind = |input: Option<SlotInput>, dim| {
            input
                .map(|slot| slot.bind_checked(dim, &vars, |value| check_runtime(kind, dim, value)))
                .transpose()
        };
        let cpu = bind(self.cpu_limit, Dimension::Cpu).context("resources.cpu_limit")?;
        let memory =
            bind(self.memory_limit_mib, Dimension::Memory).context("resources.memory_limit_mib")?;
        let mut limits = ContainerResources {
            kind,
            vars,
            cpu,
            memory,
        };
        let bindings = limits.bindings();
        bindings.check_dimensions()?;
        bindings.retain_active(&mut limits.vars);
        Ok(limits)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerResources {
    pub(in crate::config) kind: ContainerRuntimeType,
    pub vars: BTreeMap<String, LaunchVarConfig>,
    cpu: Option<Slot>,
    memory: Option<Slot>,
}

impl ContainerResources {
    pub fn bindings(&self) -> ResourceBindings {
        ResourceBindings {
            cpu_limit: self.cpu.as_ref().and_then(|s| s.variable.clone()),
            memory_limit_mib: self.memory.as_ref().and_then(|s| s.variable.clone()),
            ..Default::default()
        }
    }

    pub fn public_bindings(&self) -> Value {
        self.bindings().public()
    }

    pub fn public_resources(&self) -> Value {
        ContainerLimits {
            cpu_limit_milli: self.cpu.as_ref().and_then(|s| s.default),
            memory_limit_mib: self.memory.as_ref().and_then(|s| s.default),
        }
        .public()
    }

    pub fn selection(&self, resolved: &BTreeMap<String, String>) -> Result<ContainerLimits> {
        validate_menu(&self.vars, resolved)?;
        let limits = ContainerLimits {
            cpu_limit_milli: self
                .cpu
                .as_ref()
                .map(|s| s.resolve(Dimension::Cpu, resolved))
                .transpose()?,
            memory_limit_mib: self
                .memory
                .as_ref()
                .map(|s| s.resolve(Dimension::Memory, resolved))
                .transpose()?,
        };
        limits.validate(self.kind)?;
        Ok(limits)
    }
}
