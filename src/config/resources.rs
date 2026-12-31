//! Resource slots bind once at admission. Modal supports requests and limits,
//! while local container engines support limits only.
use super::{LaunchVarConfig, LaunchVarType, LaunchVarValue, validate_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

mod container;
pub use container::{ContainerLimits, ContainerResources};
pub(super) use container::{ContainerResourcesInput, container_resources};

// Missing fields are invalid in records and helper payloads. A present null
// means there is no explicit limit or no variable bound to that slot.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePlan {
    pub cpu_milli: u32,
    #[serde(deserialize_with = "nullable")]
    pub cpu_limit_milli: Option<u32>,
    pub memory_mib: u32,
    #[serde(deserialize_with = "nullable")]
    pub memory_limit_mib: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceBindings {
    #[serde(deserialize_with = "nullable")]
    pub cpu: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub cpu_limit: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub memory_mib: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub memory_limit_mib: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSelection {
    pub resources: ResourcePlan,
    pub bindings: ResourceBindings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dimension {
    Cpu,
    Memory,
}

impl fmt::Display for Dimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

pub(crate) fn resource_error_dimension(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<Dimension>()
        .map_or("resources", |d| d.name())
}

impl Dimension {
    fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
        }
    }

    fn check(self, value: u32) -> Result<u32> {
        match self {
            Self::Cpu => ensure!(
                (125..=64_000).contains(&value),
                "cpu must be within 0.125..=64 cores"
            ),
            Self::Memory => ensure!(
                (128..=344_064).contains(&value),
                "memory_mib must be within 128..=344064"
            ),
        }
        Ok(value)
    }

    fn pair(self, request: u32, limit: Option<u32>) -> Result<()> {
        self.check(request)?;
        if let Some(limit) = limit {
            self.check(limit)?;
            ensure!(request <= limit, "{self} limit is below its request");
        }
        Ok(())
    }

    fn public(self, value: u32) -> Value {
        match self {
            Self::Cpu if value.is_multiple_of(1000) => Value::from(value / 1000),
            Self::Cpu => Value::from(f64::from(value) / 1000.0),
            Self::Memory => Value::from(value),
        }
    }

    // Parse menu strings entirely in integer units. Require canonical spelling
    // so the exact original choice is recoverable from the stored plan.
    fn choice(self, text: &str) -> Result<u32> {
        let (whole, fraction) = match text.split_once('.') {
            Some((whole, fraction)) => {
                ensure!(
                    self == Self::Cpu
                        && (1..=3).contains(&fraction.len())
                        && fraction.bytes().all(|c| c.is_ascii_digit())
                        && !fraction.ends_with('0'),
                    "expected canonical decimal cores with at most three fractional digits"
                );
                (
                    whole,
                    fraction.parse::<u32>()? * 10u32.pow(3 - fraction.len() as u32),
                )
            }
            None => (text, 0),
        };
        ensure!(
            !whole.is_empty()
                && whole.bytes().all(|c| c.is_ascii_digit())
                && (whole == "0" || !whole.starts_with('0')),
            "expected canonical unsigned decimal {self}"
        );
        let whole = whole.parse::<u32>()?;
        let value = match self {
            Self::Cpu => whole
                .checked_mul(1000)
                .and_then(|v| v.checked_add(fraction))
                .context("cpu overflow")?,
            Self::Memory => whole,
        };
        self.check(value)
    }

    fn literal(self, input: &SlotInput) -> Result<u32> {
        let number = match (self, input) {
            (Self::Cpu, SlotInput::Integer(cores)) => u32::try_from(*cores)?
                .checked_mul(1000)
                .context("cpu overflow")?,
            (Self::Cpu, SlotInput::Float(cores)) => {
                ensure!(
                    (0.125..=64.0).contains(cores),
                    "cpu must be within 0.125..=64 cores"
                );
                let milli = (cores * 1000.0).round() as u32;
                ensure!(
                    *cores == f64::from(milli) / 1000.0,
                    "cpu must be an exact multiple of 0.001 cores"
                );
                milli
            }
            (Self::Memory, SlotInput::Integer(mib)) => u32::try_from(*mib)?,
            _ => bail!("expected integer MiB"),
        };
        self.check(number)
    }
}

impl ResourcePlan {
    pub fn validate(&self) -> Result<()> {
        Dimension::Cpu
            .pair(self.cpu_milli, self.cpu_limit_milli)
            .context(Dimension::Cpu)?;
        Dimension::Memory
            .pair(self.memory_mib, self.memory_limit_mib)
            .context(Dimension::Memory)
    }

    pub fn public(&self) -> Value {
        json!({
            "cpu": Dimension::Cpu.public(self.cpu_milli),
            "cpu_limit": self.cpu_limit_milli.map(|m| Dimension::Cpu.public(m)),
            "memory_mib": self.memory_mib,
            "memory_limit_mib": self.memory_limit_mib,
        })
    }
}

impl ResourceBindings {
    fn fields(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("cpu", self.cpu.as_deref()),
            ("cpu_limit", self.cpu_limit.as_deref()),
            ("memory_mib", self.memory_mib.as_deref()),
            ("memory_limit_mib", self.memory_limit_mib.as_deref()),
        ]
    }

    fn check_dimensions(&self) -> Result<()> {
        for cpu in [&self.cpu, &self.cpu_limit].into_iter().flatten() {
            ensure!(
                self.memory_mib.as_ref() != Some(cpu)
                    && self.memory_limit_mib.as_ref() != Some(cpu),
                "variable {cpu:?} cannot bind both CPU and memory"
            );
        }
        Ok(())
    }

    fn retain_active(&self, vars: &mut BTreeMap<String, LaunchVarConfig>) {
        vars.retain(|name, _| {
            self.fields()
                .iter()
                .any(|(_, var)| *var == Some(name.as_str()))
        });
    }

    fn public(&self) -> Value {
        self.fields()
            .into_iter()
            .filter_map(|(field, name)| name.map(|n| (field.to_owned(), Value::from(n))))
            .collect()
    }
}

impl ResourceSelection {
    pub fn validate(&self) -> Result<()> {
        self.resources.validate()?;
        let b = &self.bindings;
        let r = &self.resources;
        b.check_dimensions()?;
        for (dimension, request_name, limit_name, request, limit) in [
            (
                Dimension::Cpu,
                &b.cpu,
                &b.cpu_limit,
                r.cpu_milli,
                r.cpu_limit_milli,
            ),
            (
                Dimension::Memory,
                &b.memory_mib,
                &b.memory_limit_mib,
                r.memory_mib,
                r.memory_limit_mib,
            ),
        ] {
            for name in [request_name, limit_name].into_iter().flatten() {
                validate_target_var_name(name).context(dimension)?;
            }
            if request_name.is_some() || limit_name.is_some() {
                let limit = limit
                    .context("a variable resource requires a limit")
                    .context(dimension)?;
                if request_name == limit_name && request != limit {
                    return Err(anyhow::anyhow!(
                        "shared binding requires equal request and limit"
                    ))
                    .context(dimension);
                }
            }
        }
        Ok(())
    }

    pub fn values(&self) -> BTreeMap<String, String> {
        let public = self.resources.public();
        self.bindings
            .fields()
            .into_iter()
            .filter_map(|(field, name)| {
                name.map(|name| (name.to_owned(), public[field].to_string()))
            })
            .collect()
    }
}

pub(crate) fn validate_target_var_name(name: &str) -> Result<()> {
    ensure!(name.len() <= 64, "target variable name exceeds 64 bytes");
    validate_name("target variable", name)
}

// A target variable overrides a whole declaration. In particular it can't
// inherit the omitted type from another layer or use positional fields.
pub(super) fn target_vars<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, LaunchVarConfig>>, D::Error>
where
    D: Deserializer<'de>,
{
    let vars = toml::Table::deserialize(deserializer)?;
    for (name, declaration) in &vars {
        if declaration.get("type").is_none() {
            return Err(serde::de::Error::custom(format!(
                "vars.{name} must restate type and values for the whole declaration"
            )));
        }
    }
    vars.try_into().map(Some).map_err(serde::de::Error::custom)
}

pub(super) fn validate_menu(
    vars: &BTreeMap<String, LaunchVarConfig>,
    resolved: &BTreeMap<String, String>,
) -> Result<()> {
    ensure!(
        vars.keys().eq(resolved.keys()),
        "unexpected target variable set"
    );
    for (name, value) in resolved {
        ensure!(
            vars[name]
                .values
                .as_ref()
                .is_some_and(|menu| menu.contains(value)),
            "selection outside configured target menu"
        );
    }
    Ok(())
}

pub(super) fn validate_declarations(
    owner: &str,
    declarations: &BTreeMap<String, LaunchVarConfig>,
) -> Result<()> {
    for (name, var) in declarations {
        validate_target_var_name(name)?;
        ensure!(
            var.var_type == LaunchVarType::Enum,
            "{owner} variable {name:?} must have type enum"
        );
        let choices = var
            .values
            .as_ref()
            .with_context(|| format!("{owner} variable {name:?} must restate type and values"))?;
        var.validate(owner, name)?;
        ensure!(
            var.required || var.default.is_some(),
            "{owner} variable {name:?} needs a default or required = true"
        );
        let unique: HashSet<_> = choices.iter().collect();
        ensure!(
            unique.len() == choices.len(),
            "{owner} variable {name:?} requires distinct values"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum SlotInput {
    Integer(i64),
    Float(f64),
    Reference(String),
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourcesInput {
    cpu: Option<SlotInput>,
    cpu_limit: Option<SlotInput>,
    memory_mib: Option<SlotInput>,
    memory_limit_mib: Option<SlotInput>,
}

impl ResourcesInput {
    pub(super) fn overlay(&mut self, later: &Self) {
        self.cpu = later.cpu.clone().or(self.cpu.take());
        self.cpu_limit = later.cpu_limit.clone().or(self.cpu_limit.take());
        self.memory_mib = later.memory_mib.clone().or(self.memory_mib.take());
        self.memory_limit_mib = later
            .memory_limit_mib
            .clone()
            .or(self.memory_limit_mib.take());
    }

    pub(super) fn validate_partial(&self, vars: &BTreeMap<String, LaunchVarConfig>) -> Result<()> {
        for (field, value, dim) in [
            ("cpu", &self.cpu, Dimension::Cpu),
            ("cpu_limit", &self.cpu_limit, Dimension::Cpu),
            ("memory_mib", &self.memory_mib, Dimension::Memory),
            (
                "memory_limit_mib",
                &self.memory_limit_mib,
                Dimension::Memory,
            ),
        ] {
            if let Some(input) = value {
                input
                    .validate_partial(dim, vars)
                    .with_context(|| format!("resources.{field}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn bind(
        &self,
        vars: &mut BTreeMap<String, LaunchVarConfig>,
    ) -> Result<BoundResources> {
        let cpu = Pair::bind(
            Dimension::Cpu,
            self.cpu.as_ref(),
            self.cpu_limit.as_ref(),
            vars,
        )?;
        let memory = Pair::bind(
            Dimension::Memory,
            self.memory_mib.as_ref(),
            self.memory_limit_mib.as_ref(),
            vars,
        )?;
        let result = BoundResources { cpu, memory };
        let bindings = result.bindings();
        bindings.check_dimensions()?;
        bindings.retain_active(vars);
        Ok(result)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Slot {
    variable: Option<String>,
    default: Option<u32>,
    minimum: u32,
    maximum: u32,
}

impl SlotInput {
    fn reference(&self) -> Result<Option<&str>> {
        let Self::Reference(token) = self else {
            return Ok(None);
        };
        let name = token
            .strip_prefix("{var.")
            .and_then(|s| s.strip_suffix('}'))
            .context("expected a number or one whole {var.NAME} reference")?;
        validate_target_var_name(name)?;
        Ok(Some(name))
    }

    fn validate_partial(
        &self,
        dim: Dimension,
        vars: &BTreeMap<String, LaunchVarConfig>,
    ) -> Result<()> {
        // A different layer may declare the variable. Still validate its
        // whole token and all choices that can be checked locally.
        if self.reference()?.is_none_or(|name| vars.contains_key(name)) {
            self.bind(dim, vars)?;
        }
        Ok(())
    }

    fn bind(&self, dim: Dimension, vars: &BTreeMap<String, LaunchVarConfig>) -> Result<Slot> {
        self.bind_checked(dim, vars, |_| Ok(()))
    }

    fn bind_checked(
        &self,
        dim: Dimension,
        vars: &BTreeMap<String, LaunchVarConfig>,
        check: impl Fn(u32) -> Result<()>,
    ) -> Result<Slot> {
        let Some(name) = self.reference()? else {
            let number = dim.literal(self)?;
            check(number)?;
            return Ok(Slot {
                variable: None,
                default: Some(number),
                minimum: number,
                maximum: number,
            });
        };
        let var = vars
            .get(name)
            .with_context(|| format!("undeclared target variable {name:?}"))?;
        let mut minimum = u32::MAX;
        let mut maximum = 0;
        for choice in var.values.as_ref().context("missing enum choices")? {
            let value = dim
                .choice(choice)
                .with_context(|| format!("invalid {dim} choice for variable {name:?}"))?;
            check(value)?;
            minimum = minimum.min(value);
            maximum = maximum.max(value);
        }
        let default = match &var.default {
            Some(LaunchVarValue::String(choice)) => Some(dim.choice(choice)?),
            _ => None,
        };
        Ok(Slot {
            variable: Some(name.to_owned()),
            default,
            minimum,
            maximum,
        })
    }
}

impl Slot {
    fn resolve(&self, dimension: Dimension, values: &BTreeMap<String, String>) -> Result<u32> {
        match &self.variable {
            Some(name) => dimension.choice(
                values
                    .get(name)
                    .context("missing resolved resource variable")?,
            ),
            None => self.default.context("missing fixed resource"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pair {
    request: Slot,
    limit: Option<Slot>,
}

impl Pair {
    fn bind(
        dim: Dimension,
        request: Option<&SlotInput>,
        limit: Option<&SlotInput>,
        vars: &BTreeMap<String, LaunchVarConfig>,
    ) -> Result<Self> {
        let (field, cap) = match dim {
            Dimension::Cpu => ("resources.cpu", "resources.cpu_limit"),
            Dimension::Memory => ("resources.memory_mib", "resources.memory_limit_mib"),
        };
        let request = request
            .with_context(|| format!("{field} is required"))?
            .bind(dim, vars)
            .context(field)?;
        let limit = limit.map(|v| v.bind(dim, vars)).transpose().context(cap)?;
        if let Some(limit) = &limit {
            if request.variable.is_none() || request.variable != limit.variable {
                ensure!(
                    request.maximum <= limit.minimum,
                    "maximum {field} exceeds minimum {cap} across independent choices"
                );
            }
        } else {
            ensure!(
                request.variable.is_none(),
                "variable {field} requires explicit {cap}"
            );
        }
        Ok(Self { request, limit })
    }

    fn resolve(
        &self,
        dim: Dimension,
        values: &BTreeMap<String, String>,
    ) -> Result<(u32, Option<u32>)> {
        Ok((
            self.request.resolve(dim, values)?,
            self.limit
                .as_ref()
                .map(|limit| limit.resolve(dim, values))
                .transpose()?,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BoundResources {
    cpu: Pair,
    memory: Pair,
}

impl BoundResources {
    fn bindings(&self) -> ResourceBindings {
        ResourceBindings {
            cpu: self.cpu.request.variable.clone(),
            cpu_limit: self.cpu.limit.as_ref().and_then(|s| s.variable.clone()),
            memory_mib: self.memory.request.variable.clone(),
            memory_limit_mib: self.memory.limit.as_ref().and_then(|s| s.variable.clone()),
        }
    }

    pub(super) fn public_bindings(&self) -> Value {
        self.bindings().public()
    }

    pub(super) fn public_resources(&self) -> Value {
        json!({
            "cpu": self.cpu.request.default.map(|m| Dimension::Cpu.public(m)),
            "cpu_limit": self.cpu.limit.as_ref().and_then(|s| s.default).map(|m| Dimension::Cpu.public(m)),
            "memory_mib": self.memory.request.default,
            "memory_limit_mib": self.memory.limit.as_ref().and_then(|s| s.default),
        })
    }

    pub(super) fn selection(&self, values: &BTreeMap<String, String>) -> Result<ResourceSelection> {
        let (cpu_milli, cpu_limit_milli) = self
            .cpu
            .resolve(Dimension::Cpu, values)
            .context(Dimension::Cpu)?;
        let (memory_mib, memory_limit_mib) = self
            .memory
            .resolve(Dimension::Memory, values)
            .context(Dimension::Memory)?;
        let selection = ResourceSelection {
            resources: ResourcePlan {
                cpu_milli,
                cpu_limit_milli,
                memory_mib,
                memory_limit_mib,
            },
            bindings: self.bindings(),
        };
        selection.validate()?;
        Ok(selection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_millicore_is_a_canonical_replayable_choice() {
        for milli in 125..=64_000 {
            let public = Dimension::Cpu.public(milli);
            let text = public.to_string();
            assert_eq!(Dimension::Cpu.choice(&text).unwrap(), milli);
            let numeric = SlotInput::Float(public.as_f64().unwrap());
            assert_eq!(Dimension::Cpu.literal(&numeric).unwrap(), milli);
            assert_eq!(public.is_u64(), milli % 1000 == 0);
        }
    }
}
