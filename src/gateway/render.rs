use super::model::{
    GatewayStatus, InventoryStatus, LaunchDetail, LaunchSummary, ReadyStatus, StatusInventory,
    TargetBackend, TargetEntry, VariableMetadata,
};
use super::ops::{RemoveResult, StopResult};
use anyhow::Context;
use std::collections::BTreeMap;
use std::io::Write;

pub(super) fn render_up_result(ready: ReadyStatus) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(&ready)?);
    Ok(())
}

pub(super) fn render_stop_result(result: &StopResult) {
    if result.stopped {
        println!("{}", stop_result_text(result));
    } else {
        println!("not running");
    }
}

pub(super) fn stop_result_text(result: &StopResult) -> String {
    format!("stopped {}", result.container)
}

pub(super) fn render_remove_result(result: &RemoveResult) {
    if result.removed {
        println!("{}", remove_result_text(result));
    } else {
        println!("not found");
    }
}

pub(super) fn remove_result_text(result: &RemoveResult) -> String {
    format!("removed {}", result.container)
}

pub(super) fn render_default_selection(selection: &str) {
    println!("{selection}");
}

pub(super) fn render_status_result(result: GatewayStatus, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("{}", status_result_text(&result));
        render_container_report(result.resource_report.as_deref());
        if let Some(launch) = &result.launch {
            println!("launch: {launch}");
        }
    }
    Ok(())
}

pub(super) fn status_result_text(result: &GatewayStatus) -> String {
    format!(
        "{}: {} [{}] ({})",
        result.target,
        result.status,
        result.access,
        result.container.as_deref().unwrap_or("not-created")
    )
}

pub(super) fn render_status_all(inventory: StatusInventory, json: bool) -> anyhow::Result<()> {
    let StatusInventory {
        containers: summaries,
        modal,
        status,
    } = inventory;
    if json && modal.is_empty() && status != InventoryStatus::StateVersion {
        println!("{}", serde_json::to_string_pretty(&summaries)?);
    } else if json {
        let mut entries = summaries
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        entries.extend(modal);
        entries.extend(status.error_row(false));
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if summaries.is_empty() && modal.is_empty() && status == InventoryStatus::Complete {
        println!("No aw-gateway-managed sessions found for this user.");
    } else {
        if !summaries.is_empty() {
            println!(
                "{:<15} {:<11} {:<16} {:<13} {:<11} {:<22} STATUS",
                "TARGET", "SESSION", "LAUNCH", "ACCESS", "MODE", "CONTAINER"
            );
            for entry in summaries {
                println!(
                    "{:<15} {:<11} {:<16} {:<13} {:<11} {:<22} {}",
                    entry.target,
                    entry.session_id.as_deref().unwrap_or("-"),
                    entry.launch.as_deref().unwrap_or("-"),
                    entry.access,
                    entry.mode,
                    entry.container,
                    entry.status
                );
                render_container_report(entry.resource_report.as_deref());
            }
        }
        for entry in modal {
            println!("{}", modal_status_text(&entry));
        }
        if status == InventoryStatus::StateVersion {
            println!("Modal inventory error: state_version (inspect)");
        }
    }
    status.finish("one or more status queries were inconclusive")
}

fn modal_status_text(status: &serde_json::Value) -> String {
    let field = |key: &str| status[key].as_str().unwrap_or("-");
    let mut text = format!(
        "{} {} modal {} {}",
        field("target"),
        field("session_id"),
        field("status"),
        field("next_action")
    );
    if status["resources"].is_object() {
        text.push(' ');
        text.push_str(&resource_text(&status["resources"], None));
    }
    text
}

fn render_container_report(report: Option<&super::resources::Report>) {
    if let Some(report) = report {
        if let Some(resources) = &report.resources {
            println!("  {}", resource_text(resources, None));
        }
        if let Some(error) = report.resource_error {
            println!("  resource_error={error}");
        }
    }
}

fn resource_text(resources: &serde_json::Value, bindings: Option<&serde_json::Value>) -> String {
    let has_requests = resources.get("cpu").is_some();
    let value = |key: &str| {
        let var = bindings.and_then(|map| map[key].as_str());
        match (resources[key].is_number(), var) {
            (true, Some(name)) => format!("{} (var {name})", resources[key]),
            (true, None) => resources[key].to_string(),
            (false, Some(name)) => format!("required({name})"),
            (false, None) if has_requests => "provider".to_owned(),
            (false, None) => "engine".to_owned(),
        }
    };
    let limits = format!(
        "limits(cpu={}, memory_mib={})",
        value("cpu_limit"),
        value("memory_limit_mib")
    );
    if !has_requests {
        return limits;
    }
    format!(
        "requests(cpu={}, memory_mib={}) {limits}",
        value("cpu"),
        value("memory_mib"),
    )
}

fn write_modal_status(
    mut output: impl Write,
    status: &serde_json::Value,
    json: bool,
) -> anyhow::Result<()> {
    let text = if json {
        serde_json::to_string_pretty(status)?
    } else {
        modal_status_text(status)
    };
    // An auto-generated ID may otherwise be lost if the caller closes the
    // status pipe after the reservation has already succeeded.
    writeln!(output, "{text}")
        .and_then(|_| output.flush())
        .with_context(|| format!("write status for {}", modal_status_text(status)))
}

pub(super) fn render_modal(
    outcome: super::modal::Outcome,
    stream: bool,
    json: bool,
) -> anyhow::Result<()> {
    if !stream {
        write_modal_status(std::io::stdout().lock(), &outcome.status, json)?;
    }
    if let Some(message) = outcome.diagnostic {
        let _ = writeln!(std::io::stderr().lock(), "aw-gateway: {message}");
    }
    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

pub(super) fn render_targets(entries: Vec<TargetEntry>, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        println!(
            "{:<24} {:<24} {:<13} {:<10} CONTAINER",
            "TARGET", "IMAGE", "ACCESS", "MODE"
        );
        for entry in entries {
            let default_marker = if entry.default { " *" } else { "" };
            let (access, container) = match &entry.backend {
                TargetBackend::Container {
                    access, container, ..
                } => (access.as_str(), container.as_str()),
                #[cfg(feature = "peer")]
                TargetBackend::Peer { kind, profile, .. } => (*kind, profile.as_str()),
                TargetBackend::Modal { kind, .. } => (*kind, "-"),
            };
            println!(
                "{:<24} {:<24} {:<13} {:<10} {}{}",
                entry.target, entry.image, access, entry.mode, container, default_marker
            );
            let (resources, bindings) = match &entry.backend {
                TargetBackend::Modal {
                    resources,
                    resource_vars,
                    ..
                } => (resources, resource_vars),
                TargetBackend::Container {
                    choices: Some(options),
                    ..
                } => (&options.resources, &options.resource_vars),
                #[cfg(feature = "peer")]
                TargetBackend::Peer {
                    endpoint, backend, ..
                } => {
                    println!("  {endpoint} ({})", backend.as_str());
                    continue;
                }
                TargetBackend::Container { choices: None, .. } => continue,
            };
            println!("  {}", resource_text(resources, Some(bindings)));
        }
    }
    Ok(())
}

pub(super) fn render_launches(entries: Vec<LaunchSummary>, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if entries.is_empty() {
        println!("No launches configured.");
    } else {
        println!(
            "{:<24} {:<24} {:<25} DESCRIPTION",
            "LAUNCH", "TARGET", "REQUIRED VARS"
        );
        for entry in entries {
            let required = entry
                .vars
                .iter()
                .filter_map(|(name, var)| var.required.then_some(name.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{:<24} {:<24} {:<25} {}",
                entry.name,
                entry.target,
                required,
                entry.description.unwrap_or_default()
            );
        }
    }
    Ok(())
}

pub(super) fn render_launch_detail(detail: LaunchDetail, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&detail)?);
    } else {
        print_launch_detail(&detail);
    }
    Ok(())
}

fn print_launch_detail(detail: &LaunchDetail) {
    println!("Launch: {}", detail.name);
    println!("Target: {}", detail.target);
    if let Some(kind) = detail.kind {
        println!("Target kind: {kind}");
    }
    println!("Target mode: {}", detail.target_mode);
    println!(
        "Passthrough args: {}",
        if detail.allow_args { "yes" } else { "no" }
    );
    if let Some(container) = &detail.target_container {
        println!("Target container: {container}");
    }
    if let Some(description) = &detail.description {
        println!("Description: {description}");
    }
    if !detail.vars.is_empty() {
        println!("\nVariables:");
        for (name, var) in &detail.vars {
            println!(
                "  {name} ({}){}",
                launch_var_text(var),
                launch_var_description(var)
            );
        }
    }
    if !detail.steps.is_empty() {
        println!("\nSteps:");
        for (index, step) in detail.steps.iter().enumerate() {
            let required = if step.required {
                "required"
            } else {
                "optional"
            };
            let timeout = step
                .timeout
                .as_deref()
                .map(|value| format!(", timeout: {value}"))
                .unwrap_or_default();
            println!(
                "  {}. {} [{}/{}, {}{}]",
                index + 1,
                step.name,
                step.phase,
                step.location,
                required,
                timeout
            );
            if let Some(cwd) = &step.cwd {
                println!("     cwd: {cwd}");
            }
            if !step.env.is_empty() {
                println!("     env: {}", env_summary(&step.env));
            }
            println!("     argv: {}", step.command.join(" "));
        }
    }
    println!("\nCommand:");
    if let Some(cwd) = &detail.cwd {
        println!("  cwd: {cwd}");
    }
    if !detail.env.is_empty() {
        println!("  env: {}", env_summary(&detail.env));
    }
    println!("  argv: {}", detail.command.join(" "));
}

fn launch_var_text(var: &VariableMetadata) -> String {
    let mut parts = Vec::new();
    match (var.var_type, &var.values) {
        ("enum", Some(values)) => parts.push(format!("enum: {}", values.join(", "))),
        (var_type, _) => parts.push(var_type.to_string()),
    }
    if var.required {
        parts.push("required".into());
    } else if let Some(default) = &var.default {
        parts.push(format!("default: {}", default.rendered()));
    }
    parts.join(", ")
}

fn launch_var_description(var: &VariableMetadata) -> String {
    var.description
        .as_deref()
        .map(|description| format!(" - {description}"))
        .unwrap_or_default()
}

fn env_summary(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_resources_distinguish_engine_defaults_from_required_choices() {
        let limits = serde_json::json!({"cpu_limit":null,"memory_limit_mib":null});
        let vars = serde_json::json!({"cpu_limit":"cores"});
        assert_eq!(
            resource_text(&limits, Some(&vars)),
            "limits(cpu=required(cores), memory_mib=engine)"
        );
    }

    #[test]
    fn modal_resources_distinguish_requests_limits_and_required_input() {
        let resources = serde_json::json!({
            "cpu":null, "cpu_limit":8, "memory_mib":4096, "memory_limit_mib":null,
        });
        let bindings = serde_json::json!({"cpu":"build.cpu","memory_mib":"ram"});
        assert_eq!(
            resource_text(&resources, Some(&bindings)),
            "requests(cpu=required(build.cpu), memory_mib=4096 (var ram)) limits(cpu=8, memory_mib=provider)"
        );
        let mut status = serde_json::json!({
            "target":"builder", "session_id":"job", "status":"ready", "next_action":"run",
            "resources": resources,
        });
        status["resources"]["cpu"] = 0.125.into();
        assert_eq!(
            modal_status_text(&status),
            "builder job modal ready run requests(cpu=0.125, memory_mib=4096) limits(cpu=8, memory_mib=provider)"
        );
        status["resources"] = serde_json::Value::Null;
        assert_eq!(modal_status_text(&status), "builder job modal ready run");
    }

    #[test]
    fn modal_status_write_error_preserves_new_session_id() {
        let status = serde_json::json!({
            "target": "builder", "session_id": "allocated-id", "status": "ready",
            "next_action": "run"
        });
        let output: &mut [u8] = &mut [];
        let error = write_modal_status(output, &status, true).unwrap_err();
        assert!(
            error.to_string().contains("builder allocated-id"),
            "{error}"
        );
    }
}
