//! Admit an explicit local build session before touching provider state.
//! No container runtime, host paths, inherited environment or shell expansion.
use super::{
    GatewayOperation, GatewayOperationResult, LaunchPassthroughArgs, OperationError,
    OperationExecutionOptions, OperationMode, OperationResult,
};
use crate::config::{
    GatewayConfig, LaunchConfig, ModalTarget, ResourceSelection, resource_error_dimension,
    validate_modal_command,
};
use crate::context::{RuntimeContext, validate_runtime_context};
use crate::gateway::{
    execution::render_launch_command,
    modal::{self, Action},
    render_template_map, validate_session_id,
};
use crate::template;
use std::collections::BTreeMap;

#[derive(Debug)]
pub(in crate::gateway) struct ResourceError {
    pub(in crate::gateway) reason: &'static str,
    pub(in crate::gateway) field: String,
}

impl std::fmt::Display for ResourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)
    }
}
impl std::error::Error for ResourceError {}

/// Resolve only fresh admissions. An issued session's assertions are checked
/// against its recorded bindings, which may differ from today's declarations.
pub(in crate::gateway) fn select_resources(
    target: &ModalTarget,
    vars: &BTreeMap<String, String>,
) -> Result<ResourceSelection, ResourceError> {
    let values =
        super::types::resolve_target_vars(&target.vars, vars).map_err(|field| ResourceError {
            reason: "invalid_target_variable",
            field,
        })?;
    target.selection(&values).map_err(|error| ResourceError {
        reason: "resource_invalid",
        field: resource_error_dimension(&error).to_owned(),
    })
}

pub(super) async fn target(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    workdir: &str,
    operation: GatewayOperation,
) -> OperationResult<GatewayOperationResult> {
    use GatewayOperation as Op;
    let (target, session_id, action) = match operation {
        Op::Up {
            target,
            session_id,
            vars,
        } => {
            let generated = session_id.is_none();
            (
                target,
                session_id,
                Action::Up {
                    vars: vars.into_values(),
                    generated,
                },
            )
        }
        Op::Status { target, session_id } => (target, session_id, Action::Status),
        Op::Stop { target, session_id } => (target, session_id, Action::Stop),
        Op::Remove { target, session_id } => (target, session_id, Action::Remove),
        Op::Run {
            target: Some(target),
            session_id,
            cwd,
            command,
            options,
        } => {
            let action = command_action(workdir, None, command, cwd, BTreeMap::new(), options)?;
            (Some(target), session_id, action)
        }
        _ => {
            return Err(OperationError::disabled_action(
                "unsupported build operation",
            ));
        }
    };
    let name = target.ok_or_else(|| OperationError::invalid_request("explicit target required"))?;
    execute(cfg, context, &name, session_id, action).await
}

pub(super) fn launch(
    workdir: &str,
    name: String,
    launch: &LaunchConfig,
    values: BTreeMap<String, String>,
    args: &LaunchPassthroughArgs,
    options: OperationExecutionOptions,
) -> OperationResult<Action> {
    let vars = values
        .into_iter()
        .map(|(k, v)| (format!("var.{k}"), v))
        .collect();
    let argv = render_launch_command(&launch.command, &vars, args)?;
    let cwd = launch
        .cwd
        .as_deref()
        .map(|cwd| template::render(cwd, &vars))
        .transpose()?;
    let env = render_template_map(&launch.env, &vars)?;
    command_action(workdir, Some(name), argv, cwd, env, options)
}

fn command_action(
    workdir: &str,
    launch: Option<String>,
    argv: Vec<String>,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    options: OperationExecutionOptions,
) -> OperationResult<Action> {
    if options.mode != OperationMode::Stream {
        return Err(OperationError::disabled_action(
            "build commands require foreground execution",
        ));
    }
    let cwd = cwd.unwrap_or_else(|| workdir.to_owned());
    validate_modal_command(&argv, Some(&cwd), &env)?;
    Ok(Action::Exec {
        launch,
        argv,
        cwd,
        env,
    })
}

pub(super) async fn execute(
    cfg: &GatewayConfig,
    context: &RuntimeContext,
    target: &str,
    session_id: Option<String>,
    action: Action,
) -> OperationResult<GatewayOperationResult> {
    validate_runtime_context(&cfg.context_vars, context)?;
    let session_id = match session_id {
        Some(value) => {
            validate_session_id(&value)
                .map_err(|e| OperationError::invalid_session(e.to_string()))?;
            value
        }
        None => {
            let Action::Up { vars, .. } = &action else {
                return Err(OperationError::invalid_session(format!(
                    "Modal target {target:?} requires --session-id"
                )));
            };
            // A generated ID is fresh-only. Reject invalid input before a
            // generated ID can appear in status or cause local state writes.
            let builder = cfg
                .modal_targets()
                .get(target)
                .ok_or_else(|| OperationError::invalid_request("unknown Modal target"))?;
            select_resources(builder, vars).map_err(|error| {
                OperationError::invalid_request(format!(
                    "{} for target {target:?}, field {:?}. See aw-gateway targets --json",
                    error.reason, error.field
                ))
            })?;
            crate::random::random_hex(16)?
        }
    };
    let stream = matches!(action, Action::Exec { .. });
    let outcome = modal::execute(cfg, context, target, &session_id, action)
        .await
        .unwrap_or_else(|error| modal::unavailable(target, &session_id, &error));
    Ok(GatewayOperationResult::Modal { outcome, stream })
}
