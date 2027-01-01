//! One foreground guest invocation per copy. Nothing from the remote byte
//! stream selects the root destination or becomes a command on the host.
mod filters;
mod paths;
#[cfg(feature = "peer")]
mod peer;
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
pub(super) const GUEST: &str = include_str!("copy/guest.py");
const _: () = assert!(GUEST.len() + MAX_PATH + 512 < 64 * 1024);

pub(super) fn validate_relative(path: &str) -> Result<()> {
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

// The same source scan, receiver staging and filters apply to all transports.
// A download on a peer needs its own copy of the bounded filter packet
// because HTTP request EOF and guest stdin EOF have different meanings.
async fn prepare(plan: &paths::Plan, args: &CopyArgs) -> Result<(Transfer, Option<Vec<u8>>)> {
    let upload = plan.upload_destination();
    let host = plan.host.clone();
    let rules = plan
        .filtered
        .then(|| filters::Rules::load(plan, &args.exclude, args.gitignore))
        .transpose()?;
    if upload.is_some() {
        let source = tokio::task::spawn_blocking(move || send::scan_filtered(&host, rules))
            .await
            .context("scan upload")??;
        Ok((
            Transfer::new(Some(source), None, upload, args.compress)?,
            None,
        ))
    } else {
        let packet = rules.as_ref().map(|rules| rules.packet.clone());
        Ok((
            Transfer::new(None, Some((host, rules)), None, args.compress)?,
            packet,
        ))
    }
}

pub(super) async fn run(
    cfg: GatewayConfig,
    context: RuntimeContext,
    args: CopyArgs,
) -> Result<i32> {
    let plan = paths::Plan::parse(&args)?;
    let target = &plan.target;
    #[cfg(feature = "peer")]
    if cfg.targets.peers.contains_key(target) {
        ensure!(
            context.is_empty(),
            "peer targets do not accept runtime context"
        );
        let id = args
            .session_id
            .as_deref()
            .context("cp requires --session-id for a peer target")?;
        validate_session_id(id)?;
        plan.protect(&cfg, &context, Some(id))?;
        let (transfer, filter_packet) = prepare(&plan, &args).await?;
        return peer::copy(&cfg, &plan, id, args.compress, filter_packet, transfer).await;
    }
    validate_runtime_context(&cfg.context_vars, &context)?;
    let is_modal = cfg.modal_targets().contains_key(target);
    ensure!(
        is_modal || cfg.targets.containers.contains_key(target),
        "cp requires an exact configured target name"
    );
    let ephemeral = is_modal || cfg.effective_target(target)?.mode == TargetMode::Ephemeral;
    let id = args.session_id.clone();
    match (ephemeral, id.as_deref()) {
        (true, Some(id)) => validate_session_id(id)?,
        (true, None) => anyhow::bail!("cp requires --session-id for an ephemeral target"),
        (false, Some(_)) => anyhow::bail!("--session-id is only valid for ephemeral targets"),
        _ => {}
    }
    plan.protect(&cfg, &context, id.as_deref())?;
    let command = plan.command(args.compress);
    if is_modal {
        return modal::copy(
            &cfg,
            &context,
            target,
            id.as_deref().context("missing session ID")?,
            command,
            prepare(&plan, &args).await?.0,
        )
        .await;
    }
    let runtime = Runtime::from_config(cfg, Some(target), id, false, None, context).await?;
    plan.check_container(&runtime)?;
    execution::copy(runtime, command, prepare(&plan, &args).await?.0).await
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
