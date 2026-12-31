//! One foreground guest invocation per copy. Nothing from the remote byte
//! stream selects the root destination or becomes a command on the host.
mod filters;
mod paths;
mod receive;
mod send;
mod transport;

use super::{
    GatewayConfig, Runtime, RuntimeContext, execution, modal, validate_runtime_context,
    validate_session_id,
};
use crate::cli::CopyArgs;
use crate::config::{TargetMode, WorkspaceCleanup};
use anyhow::{Context, Result, ensure};
use std::path::Path;
pub(super) use transport::Transfer;

const MAGIC: &[u8; 5] = b"AWCP1";
const MAX_PATH: usize = 4096;
const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const GUEST: &str = include_str!("copy/guest.py");
const _: () = assert!(GUEST.len() + MAX_PATH + 512 < 64 * 1024);

fn validate_relative(path: &str) -> Result<()> {
    ensure!(
        path.len() <= MAX_PATH && !path.contains('\\') && !path.chars().any(char::is_control),
        "invalid copy path"
    );
    for (index, component) in path.split('/').enumerate() {
        ensure!(
            index < 128
                && component.len() <= 255
                && !matches!(component, "" | "." | ".." | ".aw-gateway"),
            "invalid or reserved copy path component"
        );
    }
    Ok(())
}

fn disposable(in_workspace: bool, cleanup: WorkspaceCleanup, stop: bool, remove: bool) -> bool {
    if in_workspace {
        cleanup != WorkspaceCleanup::Never
    } else {
        stop && remove
    }
}

/// Called under the startup lock before creating the session, and once
/// more while still holding our marker, before normal post-session cleanup.
pub(super) async fn check_retention(
    runtime: &Runtime,
    upload: Option<&Path>,
    started: bool,
) -> Result<()> {
    let Some(dest) = upload else { return Ok(()) };
    let target = &runtime.target;
    if !disposable(
        dest.starts_with(&runtime.paths.workspace_container_path),
        target.workspace.cleanup,
        target.stop_when_idle,
        target.remove_on_stop,
    ) {
        return Ok(());
    }
    let _lock = if started {
        Some(runtime.acquire_lifecycle_lock().await?)
    } else {
        None
    };
    let sessions = runtime.active_session_markers_async().await?;
    ensure!(
        sessions.iter().any(|s| s.gateway_pid != std::process::id()
            && s.container == runtime.identity.container_name),
        "not_retained: uploaded files may not be retained after idle cleanup. Use a retained workspace or keep another session active"
    );
    Ok(())
}

pub(super) async fn run(
    cfg: GatewayConfig,
    context: RuntimeContext,
    args: CopyArgs,
) -> Result<i32> {
    validate_runtime_context(&cfg.context_vars, &context)?;
    let plan = paths::Plan::parse(&args)?;
    let target = &plan.target;
    let is_modal = cfg.modal_targets().contains_key(target);
    ensure!(
        is_modal || cfg.targets.containers.contains_key(target),
        "cp requires an exact configured target name"
    );
    let ephemeral = is_modal || cfg.effective_target(target)?.mode == TargetMode::Ephemeral;
    let id = args.session_id;
    match (ephemeral, id.as_deref()) {
        (true, Some(id)) => validate_session_id(id)?,
        (true, None) => anyhow::bail!("cp requires --session-id for an ephemeral target"),
        (false, Some(_)) => anyhow::bail!("--session-id is only valid for ephemeral targets"),
        _ => {}
    }
    plan.protect(&cfg, &context, id.as_deref())?;
    let command = plan.command(args.compress);
    let transfer = || async {
        let upload = plan.upload_destination();
        let host = plan.host.clone();
        let rules = plan
            .filtered
            .then(|| filters::Rules::load(&plan, &args.exclude, args.gitignore))
            .transpose()?;
        let (source, download) = if upload.is_some() {
            (
                Some(
                    tokio::task::spawn_blocking(move || send::scan_filtered(&host, rules))
                        .await
                        .context("scan upload")??,
                ),
                None,
            )
        } else {
            (None, Some((host, rules)))
        };
        Transfer::new(source, download, upload, args.compress)
    };
    if is_modal {
        return modal::copy(
            &cfg,
            &context,
            target,
            id.as_deref().context("missing session ID")?,
            command,
            transfer().await?,
        )
        .await;
    }
    let runtime = Runtime::from_config(cfg, Some(target), id, false, None, context).await?;
    plan.check_container(&runtime)?;
    execution::copy(runtime, command, transfer().await?).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retention_uses_cleanup_policy_independently_of_target_mode() {
        for stop in [false, true] {
            for remove in [false, true] {
                for cleanup in [
                    WorkspaceCleanup::Never,
                    WorkspaceCleanup::Success,
                    WorkspaceCleanup::Always,
                ] {
                    assert_eq!(
                        disposable(true, cleanup, stop, remove),
                        cleanup != WorkspaceCleanup::Never
                    );
                    assert_eq!(disposable(false, cleanup, stop, remove), stop && remove);
                }
            }
        }
    }
}
