use crate::config;
use crate::context::ContextValidationError;
use crate::gateway::failures::{AgentNotReady, ContainerNotFound};
use crate::runtime::GatewayLabelError;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug)]
pub(in crate::gateway) enum OperationError {
    InvalidRequest { message: String },
    // HTTP allowlist failures happen before operation dispatch, but use this
    // variant so transport-visible operation denials share one projection path.
    DisabledAction { message: String },
    UnknownLaunch { message: String },
    InvalidLaunchVariable { message: String },
    InvalidLaunchArgs { message: String },
    InvalidSession { message: String },
    AgentNotReady { source: anyhow::Error },
    ContainerNotFound { source: anyhow::Error },
    ContainerLabelMismatch { source: anyhow::Error },
    OperationFailed { source: anyhow::Error },
}

impl OperationError {
    pub(in crate::gateway) fn invalid_request(message: impl Into<String>) -> Self {
        Self::InvalidRequest {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn disabled_action(message: impl Into<String>) -> Self {
        Self::DisabledAction {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn unknown_launch(message: impl Into<String>) -> Self {
        Self::UnknownLaunch {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn invalid_launch_variable(message: impl Into<String>) -> Self {
        Self::InvalidLaunchVariable {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn invalid_launch_args(message: impl Into<String>) -> Self {
        Self::InvalidLaunchArgs {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn invalid_session(message: impl Into<String>) -> Self {
        Self::InvalidSession {
            message: message.into(),
        }
    }

    pub(in crate::gateway) fn operation_failed(source: anyhow::Error) -> Self {
        if source.chain().any(|err| err.is::<ContextValidationError>()) {
            return Self::InvalidRequest {
                message: source.to_string(),
            };
        }
        if source.chain().any(|err| err.is::<AgentNotReady>()) {
            return Self::AgentNotReady { source };
        }
        if source.chain().any(|err| err.is::<ContainerNotFound>()) {
            return Self::ContainerNotFound { source };
        }
        if source.chain().any(|err| err.is::<GatewayLabelError>()) {
            return Self::ContainerLabelMismatch { source };
        }
        Self::OperationFailed { source }
    }
}

impl From<anyhow::Error> for OperationError {
    fn from(source: anyhow::Error) -> Self {
        Self::operation_failed(source)
    }
}

impl fmt::Display for OperationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest { message }
            | Self::DisabledAction { message }
            | Self::UnknownLaunch { message }
            | Self::InvalidLaunchVariable { message }
            | Self::InvalidLaunchArgs { message }
            | Self::InvalidSession { message } => formatter.write_str(message),
            Self::AgentNotReady { source }
            | Self::ContainerNotFound { source }
            | Self::ContainerLabelMismatch { source }
            | Self::OperationFailed { source } => fmt::Display::fmt(source, formatter),
        }
    }
}

impl std::error::Error for OperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AgentNotReady { source }
            | Self::ContainerNotFound { source }
            | Self::ContainerLabelMismatch { source }
            | Self::OperationFailed { source } => Some(source.as_ref()),
            Self::InvalidRequest { .. }
            | Self::DisabledAction { .. }
            | Self::UnknownLaunch { .. }
            | Self::InvalidLaunchVariable { .. }
            | Self::InvalidLaunchArgs { .. }
            | Self::InvalidSession { .. } => None,
        }
    }
}

pub(in crate::gateway) type OperationResult<T> = Result<T, OperationError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::gateway) enum OperationMode {
    Wait,
    Stream,
    // Fire-and-forget execution. The returned operation_id is a log
    // correlation handle only; there is no queryable operation registry.
    Detach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gateway) struct OutputSelection {
    pub(in crate::gateway) stdout: bool,
    pub(in crate::gateway) stderr: bool,
}

impl OutputSelection {
    pub(in crate::gateway) const BOTH: Self = Self {
        stdout: true,
        stderr: true,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gateway) struct OperationExecutionOptions {
    pub(in crate::gateway) mode: OperationMode,
    pub(in crate::gateway) output: OutputSelection,
}

impl OperationExecutionOptions {
    pub(in crate::gateway) const STREAM: Self = Self {
        mode: OperationMode::Stream,
        output: OutputSelection::BOTH,
    };

    #[cfg(test)]
    pub(in crate::gateway) const WAIT: Self = Self {
        mode: OperationMode::Wait,
        output: OutputSelection::BOTH,
    };

    #[cfg(test)]
    pub(in crate::gateway) const DETACH: Self = Self {
        mode: OperationMode::Detach,
        output: OutputSelection::BOTH,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gateway) enum ExecutionOutcome {
    Streamed {
        exit_code: i32,
    },
    // Captured output remains bytes internally. The future HTTP JSON layer must
    // choose its own encoding policy instead of inheriting an accidental string conversion.
    Captured {
        exit_code: i32,
        stdout: Option<CapturedStream>,
        stderr: Option<CapturedStream>,
    },
    // The operation_id is intentionally not a registry key. Detached
    // background failures are logged and cannot be queried through the API.
    Detached {
        operation_id: String,
    },
    Canceled {
        exit_code: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::gateway) struct CapturedStream {
    pub(in crate::gateway) bytes: Vec<u8>,
    pub(in crate::gateway) truncated: bool,
}

impl CapturedStream {
    pub(in crate::gateway) fn new(bytes: Vec<u8>, truncated: bool) -> Self {
        Self { bytes, truncated }
    }
}

impl ExecutionOutcome {
    pub(in crate::gateway) fn new(exit_code: i32) -> Self {
        Self::Streamed { exit_code }
    }

    #[cfg(test)]
    pub(in crate::gateway) fn captured(
        exit_code: i32,
        stdout: Option<Vec<u8>>,
        stderr: Option<Vec<u8>>,
    ) -> Self {
        Self::captured_streams(
            exit_code,
            stdout.map(|bytes| CapturedStream::new(bytes, false)),
            stderr.map(|bytes| CapturedStream::new(bytes, false)),
        )
    }

    pub(in crate::gateway) fn captured_streams(
        exit_code: i32,
        stdout: Option<CapturedStream>,
        stderr: Option<CapturedStream>,
    ) -> Self {
        Self::Captured {
            exit_code,
            stdout,
            stderr,
        }
    }

    pub(in crate::gateway) fn detached(operation_id: String) -> Self {
        Self::Detached { operation_id }
    }

    pub(in crate::gateway) fn canceled(exit_code: Option<i32>) -> Self {
        Self::Canceled { exit_code }
    }

    pub(in crate::gateway) fn is_canceled(&self) -> bool {
        matches!(self, Self::Canceled { .. })
    }

    pub(in crate::gateway) fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Streamed { exit_code } | Self::Captured { exit_code, .. } => Some(*exit_code),
            Self::Canceled { exit_code } => *exit_code,
            Self::Detached { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::gateway) struct LaunchPassthroughArgs {
    values: Vec<String>,
}

impl LaunchPassthroughArgs {
    pub(in crate::gateway) fn from_strings(values: Vec<String>) -> OperationResult<Self> {
        if values.iter().any(|value| value.is_empty()) {
            return Err(OperationError::invalid_launch_args(
                "launch args must not contain empty strings",
            ));
        }
        Ok(Self { values })
    }

    pub(in crate::gateway) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub(in crate::gateway) fn as_slice(&self) -> &[String] {
        &self.values
    }
}

#[derive(Clone, Copy)]
enum VariableScope {
    Launch,
    Target,
}

fn collect_cli_pairs<T>(
    supplied: Vec<String>,
    scope: VariableScope,
    convert: impl Fn(String) -> T,
) -> OperationResult<BTreeMap<String, T>> {
    let mut values = BTreeMap::new();
    for raw in supplied {
        let Some((key, value)) = raw.split_once('=') else {
            return Err(match scope {
                VariableScope::Launch => {
                    OperationError::invalid_launch_variable("--var must be key=value")
                }
                VariableScope::Target => {
                    let field = if config::validate_target_var_name(&raw).is_ok() {
                        format!(" for {raw:?}")
                    } else {
                        String::new()
                    };
                    OperationError::invalid_request(format!(
                        "up --var must be name=value. Missing target variable value{field}"
                    ))
                }
            });
        };
        if matches!(scope, VariableScope::Target) {
            if config::validate_target_var_name(key).is_err() {
                let name: String = key.chars().take(65).collect();
                return Err(OperationError::invalid_request(format!(
                    "invalid target variable name {name:?} on up --var"
                )));
            }
            if value.is_empty() {
                return Err(OperationError::invalid_request(format!(
                    "empty value for target variable {key:?} on up --var"
                )));
            }
        }
        if values
            .insert(key.to_owned(), convert(value.to_owned()))
            .is_some()
        {
            return Err(match scope {
                VariableScope::Launch => OperationError::invalid_launch_variable(format!(
                    "duplicate launch variable {key:?}"
                )),
                VariableScope::Target => OperationError::invalid_request(format!(
                    "duplicate target variable {key:?} on up --var"
                )),
            });
        }
    }
    Ok(values)
}

// An assertion about an existing session must retain its original spelling.
// Only validate syntax here. The owner resolves new admissions under its lock.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::gateway) struct SuppliedTargetVars(BTreeMap<String, String>);

impl SuppliedTargetVars {
    pub(in crate::gateway) fn from_cli_pairs(pairs: Vec<String>) -> OperationResult<Self> {
        collect_cli_pairs(pairs, VariableScope::Target, std::convert::identity).map(Self)
    }

    pub(super) fn values(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    pub(super) fn first_name(&self) -> Option<&str> {
        self.0.keys().next().map(String::as_str)
    }

    pub(super) fn into_values(self) -> BTreeMap<String, String> {
        self.0
    }
}

enum VariableIssue {
    Unknown,
    Missing,
    Invalid(OperationError),
}

fn resolve_variables<V, E>(
    declarations: &BTreeMap<String, config::LaunchVarConfig>,
    supplied: &BTreeMap<String, V>,
    canonical: impl Fn(&V) -> CanonicalLaunchVarValue,
    failure: impl Fn(&str, VariableIssue) -> E,
) -> Result<BTreeMap<String, String>, E> {
    for key in supplied.keys() {
        if !declarations.contains_key(key) {
            return Err(failure(key, VariableIssue::Unknown));
        }
    }
    let mut resolved = BTreeMap::new();
    for (name, var) in declarations {
        let value = if let Some(value) = supplied.get(name) {
            canonical(value)
        } else if let Some(default) = &var.default {
            CanonicalLaunchVarValue::from_config_default(default)
        } else if var.required {
            return Err(failure(name, VariableIssue::Missing));
        } else {
            continue;
        };
        let value = value
            .coerce_for_config(name, var)
            .map_err(|e| failure(name, VariableIssue::Invalid(e)))?;
        resolved.insert(name.clone(), value.rendered());
    }
    Ok(resolved)
}

// Only the validated field name may cross the provider diagnostic boundary.
// Never include raw values, coercion errors or the current menu in state.
pub(in crate::gateway) fn resolve_target_vars(
    declarations: &BTreeMap<String, config::LaunchVarConfig>,
    supplied: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    resolve_variables(
        declarations,
        supplied,
        |value| CanonicalLaunchVarValue::String(value.clone()),
        |name, _| name.to_owned(),
    )
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::gateway) struct SuppliedLaunchVars {
    values: BTreeMap<String, CanonicalLaunchVarValue>,
}

impl SuppliedLaunchVars {
    pub(in crate::gateway) fn from_cli_pairs(supplied: Vec<String>) -> OperationResult<Self> {
        Ok(Self {
            values: collect_cli_pairs(
                supplied,
                VariableScope::Launch,
                CanonicalLaunchVarValue::String,
            )?,
        })
    }

    pub(in crate::gateway) fn resolve(
        &self,
        declarations: &BTreeMap<String, config::LaunchVarConfig>,
    ) -> OperationResult<BTreeMap<String, String>> {
        resolve_variables(
            declarations,
            &self.values,
            Clone::clone,
            |name, issue| match issue {
                VariableIssue::Unknown => OperationError::invalid_launch_variable(format!(
                    "unknown launch variable {name:?}"
                )),
                VariableIssue::Missing => OperationError::invalid_launch_variable(format!(
                    "missing required launch variable {name:?}"
                )),
                VariableIssue::Invalid(error) => error,
            },
        )
    }

    pub(in crate::gateway) fn insert(
        &mut self,
        key: String,
        value: CanonicalLaunchVarValue,
    ) -> OperationResult<()> {
        if self.values.insert(key.clone(), value).is_some() {
            return Err(OperationError::invalid_launch_variable(format!(
                "duplicate launch variable {key:?}"
            )));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::gateway) fn get(&self, key: &str) -> Option<&CanonicalLaunchVarValue> {
        self.values.get(key)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::gateway) enum CanonicalLaunchVarValue {
    String(String),
    Boolean(bool),
    Number(String),
}

impl CanonicalLaunchVarValue {
    pub(in crate::gateway) fn from_config_default(value: &config::LaunchVarValue) -> Self {
        match value {
            config::LaunchVarValue::String(value) => Self::String(value.clone()),
            config::LaunchVarValue::Boolean(value) => Self::Boolean(*value),
            config::LaunchVarValue::Integer(value) => Self::Number(value.to_string()),
            config::LaunchVarValue::Float(value) => {
                Self::Number(config::canonical_number_string(*value))
            }
        }
    }

    pub(in crate::gateway) fn from_json_string(value: String) -> Self {
        Self::String(value)
    }

    pub(in crate::gateway) fn from_json_bool(value: bool) -> Self {
        Self::Boolean(value)
    }

    #[cfg(any(not(feature = "peer"), test))]
    pub(in crate::gateway) fn from_json_number(
        key: &str,
        integer: Option<i64>,
        float: Option<f64>,
    ) -> Result<Self, String> {
        if let Some(value) = integer {
            Ok(Self::Number(value.to_string()))
        } else {
            let value = float
                .ok_or_else(|| format!("invalid launch variable {key:?}: number must be finite"))?;
            if !value.is_finite() {
                return Err(format!(
                    "invalid launch variable {key:?}: number must be finite"
                ));
            }
            Ok(Self::Number(config::canonical_number_string(value)))
        }
    }

    pub(in crate::gateway) fn coerce_for_config(
        &self,
        name: &str,
        var: &config::LaunchVarConfig,
    ) -> OperationResult<Self> {
        match var.var_type {
            config::LaunchVarType::String => match self {
                Self::String(value) => {
                    validate_launch_var_string(name, value)?;
                    Ok(Self::String(value.clone()))
                }
                _ => Err(OperationError::invalid_launch_variable(format!(
                    "invalid string launch variable {name:?}; expected string"
                ))),
            },
            config::LaunchVarType::Enum => {
                let Self::String(value) = self else {
                    return Err(OperationError::invalid_launch_variable(format!(
                        "invalid enum launch variable {name:?}; expected string"
                    )));
                };
                validate_launch_var_string(name, value)?;
                let values = var.values.as_deref().unwrap_or(&[]);
                if values.iter().any(|allowed| allowed == value) {
                    Ok(Self::String(value.clone()))
                } else {
                    Err(OperationError::invalid_launch_variable(format!(
                        "invalid enum launch variable {name:?}; expected one of {}",
                        values.join(", ")
                    )))
                }
            }
            config::LaunchVarType::Boolean => match self {
                Self::Boolean(value) => Ok(Self::Boolean(*value)),
                Self::String(value) if value == "true" || value == "false" => {
                    Ok(Self::Boolean(value == "true"))
                }
                _ => Err(OperationError::invalid_launch_variable(format!(
                    "invalid boolean launch variable {name:?}; expected true or false"
                ))),
            },
            config::LaunchVarType::Number => match self {
                Self::Number(value) => Ok(Self::Number(value.clone())),
                Self::String(value) => {
                    let parsed = value.parse::<f64>().map_err(|_| {
                        OperationError::invalid_launch_variable(format!(
                            "invalid number launch variable {name:?}"
                        ))
                    })?;
                    if !parsed.is_finite() {
                        return Err(OperationError::invalid_launch_variable(format!(
                            "invalid number launch variable {name:?}; expected finite number"
                        )));
                    }
                    Ok(Self::Number(canonical_cli_number(value, parsed)))
                }
                Self::Boolean(_) => Err(OperationError::invalid_launch_variable(format!(
                    "invalid number launch variable {name:?}"
                ))),
            },
        }
    }

    pub(in crate::gateway) fn rendered(&self) -> String {
        match self {
            Self::String(value) | Self::Number(value) => value.clone(),
            Self::Boolean(value) => value.to_string(),
        }
    }
}

fn validate_launch_var_string(name: &str, value: &str) -> OperationResult<()> {
    config::validate_launch_var_string_value(value).map_err(|reason| {
        OperationError::invalid_launch_variable(format!(
            "invalid launch variable {name:?}; {reason}"
        ))
    })
}

fn canonical_cli_number(raw: &str, parsed: f64) -> String {
    if raw.parse::<i64>().is_ok() {
        raw.trim_start_matches('+').to_string()
    } else {
        config::canonical_number_string(parsed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gateway) struct StopResult {
    pub(in crate::gateway) container: String,
    pub(in crate::gateway) stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gateway) struct RemoveResult {
    pub(in crate::gateway) container: String,
    pub(in crate::gateway) removed: bool,
}
