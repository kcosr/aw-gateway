use super::copy::Transfer;
use super::{
    OperationSessionGuard, Runtime, SessionOutcome, ensure_launch_templates_supported,
    exec_container_command_with_cancel, exec_container_command_with_options,
    final_container_exec_spec, launch_final_env, launch_template_vars, render_launch_cwd,
    render_template_map, run_launch_steps,
};
use crate::config::LaunchConfig;
use crate::gateway::model::ReadyStatus;
use crate::gateway::ops::{
    ExecutionOutcome, LaunchPassthroughArgs, OperationExecutionOptions, OperationMode,
    OutputSelection,
};
use crate::paths;
use crate::runtime::{ContainerExecFiles, ContainerExecSpec, ContainerExecStatusResult};
#[cfg(not(feature = "peer"))]
use crate::runtime::{ContainerPtySession, ContainerPtySize};
use crate::template;
use anyhow::Context;
use std::collections::BTreeMap;
use std::path::Path;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy)]
pub(super) enum OperationSessionSpec {
    RunCommand,
    Launch,
}

impl OperationSessionSpec {
    fn kind(self) -> &'static str {
        match self {
            Self::RunCommand => "run-command",
            Self::Launch => "launch",
        }
    }

    fn uses_launch_marker(self) -> bool {
        matches!(self, Self::Launch)
    }

    fn warn_fire_and_forget_failure(self, operation_id: &str, err: &anyhow::Error) {
        match self {
            Self::RunCommand => {
                tracing::warn!(
                    operation_id = %operation_id,
                    error = %err,
                    "detached run operation failed"
                );
            }
            Self::Launch => {
                tracing::warn!(
                    operation_id = %operation_id,
                    error = %err,
                    "detached launch operation failed"
                );
            }
        }
    }
}

pub(super) struct OperationRunner {
    runtime: Runtime,
    options: OperationExecutionOptions,
    session_spec: OperationSessionSpec,
    body: OperationBody,
}

impl OperationRunner {
    pub(super) fn run_command(
        runtime: Runtime,
        options: OperationExecutionOptions,
        cwd: Option<String>,
        command: Vec<String>,
    ) -> Self {
        Self {
            runtime,
            options,
            session_spec: OperationSessionSpec::RunCommand,
            body: OperationBody::Run { cwd, command },
        }
    }

    pub(super) fn launch(
        runtime: Runtime,
        options: OperationExecutionOptions,
        launch: LaunchConfig,
        resolved_vars: BTreeMap<String, String>,
        args: LaunchPassthroughArgs,
    ) -> Self {
        debug_assert!(
            runtime.identity.launch_name.is_some(),
            "launch operations require a launch name on the runtime"
        );
        Self {
            runtime,
            options,
            session_spec: OperationSessionSpec::Launch,
            body: OperationBody::Launch {
                launch,
                resolved_vars,
                args,
            },
        }
    }

    pub(super) async fn run(self) -> anyhow::Result<ExecutionOutcome> {
        if self.options.mode == OperationMode::Detach {
            return self.spawn_detached().await;
        }
        let Self {
            runtime,
            options,
            session_spec,
            body,
        } = self;
        let session = runtime.begin_operation_session();
        run_operation_session(runtime, session_spec, session, body, options).await
    }

    pub(super) async fn run_cancelable(
        self,
        cancel: CancellationToken,
    ) -> anyhow::Result<ExecutionOutcome> {
        if self.options.mode == OperationMode::Detach {
            return self.spawn_detached().await;
        }
        let Self {
            runtime,
            options,
            session_spec,
            body,
        } = self;
        let session = runtime.begin_operation_session();
        run_operation_session_cancelable(runtime, session_spec, session, body, options, cancel)
            .await
    }

    #[cfg(not(feature = "peer"))]
    pub(super) async fn prepare(self) -> anyhow::Result<PreparedExecution> {
        let Self {
            runtime,
            session_spec,
            body,
            options,
        } = self;
        let mut session = runtime.begin_operation_session();
        let prepared = match prepare_operation_session_body(
            &runtime,
            session_spec,
            &mut session,
            body,
            options.mode,
            None,
            None,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(err) => {
                return match runtime
                    .finish_operation_session::<PreparedCommand>(
                        session,
                        Err(err),
                        SessionOutcome::Failure,
                    )
                    .await
                {
                    Ok(_) => unreachable!("failed preparation cannot finish successfully"),
                    Err(err) => Err(err),
                };
            }
        };
        Ok(PreparedExecution {
            runtime,
            session,
            prepared,
        })
    }

    async fn spawn_detached(self) -> anyhow::Result<ExecutionOutcome> {
        // Detach is explicitly fire-and-forget. This id is emitted in the
        // response and logs so operators can correlate failures, not look up
        // operation status later.
        let operation_id = super::session::generate_session_id_value()?;
        let Self {
            runtime,
            session_spec,
            body,
            options: _,
        } = self;
        let session = runtime.begin_operation_session();
        let background_id = operation_id.clone();
        tokio::spawn(async move {
            let result = run_operation_session(
                runtime,
                session_spec,
                session,
                body,
                detach_discard_options(),
            )
            .await;
            if let Err(err) = result {
                session_spec.warn_fire_and_forget_failure(&background_id, &err);
            }
        });
        Ok(ExecutionOutcome::detached(operation_id))
    }
}

pub(super) async fn run_container_command_with_runtime(
    runtime: Runtime,
    cwd: Option<String>,
    command: Vec<String>,
    options: OperationExecutionOptions,
) -> anyhow::Result<ExecutionOutcome> {
    OperationRunner::run_command(runtime, options, cwd, command)
        .run()
        .await
}

/// Keep the session marker and agent hold through verification and publication.
pub(super) async fn copy(
    runtime: Runtime,
    command: Vec<String>,
    transfer: Transfer,
) -> anyhow::Result<i32> {
    let mut session = runtime.begin_operation_session();
    let cancel = transfer.completion.cancel.clone();
    let operation = execute_copy(&runtime, &mut session, command, transfer);
    let foreground =
        run_foreground_operation_session(operation, cancel, ForegroundKind::Copy).await;
    let outcome = finish_foreground_operation(runtime, session, foreground).await?;
    outcome.exit_code().context("container copy canceled")
}

async fn execute_copy(
    runtime: &Runtime,
    session: &mut OperationSessionGuard,
    command: Vec<String>,
    transfer: Transfer,
) -> anyhow::Result<ExecutionOutcome> {
    let Transfer {
        stdin,
        stdout,
        stderr,
        completion,
    } = transfer;
    let upload = completion.upload.clone();
    let cancel = completion.cancel.clone();
    // Drop every engine-side pipe end before joining the codec, even when
    // startup fails. Keep the session alive until verification and publication
    // finish so that a local transfer error counts as a failed operation.
    let result = async {
        let files = ContainerExecFiles::new(stdin, stdout, stderr)?;
        anyhow::ensure!(!cancel.is_cancelled(), "container copy canceled");
        let prepared = prepare_operation_session_body(
            runtime,
            OperationSessionSpec::RunCommand,
            session,
            OperationBody::Run { cwd: None, command },
            OperationMode::Stream,
            Some(&cancel),
            upload.as_deref(),
        )
        .await?;
        anyhow::ensure!(!cancel.is_cancelled(), "container copy canceled");
        match runtime
            .container_runtime
            .exec_cancelable_with_files(&prepared.exec_spec, cancel.clone(), Some(files))
            .await?
        {
            ContainerExecStatusResult::Completed(code) => Ok(code),
            ContainerExecStatusResult::Canceled => anyhow::bail!("container copy canceled"),
        }
    }
    .await;
    let code = completion.finish(result).await?;
    if code == 0 {
        super::copy::check_retention(runtime, upload.as_deref(), true).await?;
    }
    Ok(ExecutionOutcome::new(code))
}

pub(super) async fn run_owner(runtime: Runtime) -> anyhow::Result<ExecutionOutcome> {
    runtime.check_owner()?;
    let mut session = runtime.begin_operation_session();
    let cancel = CancellationToken::new();
    let operation = async {
        let (marker, ready) = runtime
            .start_session("owner", false, Some(&cancel), None)
            .await?;
        session.session = Some(marker);
        runtime.serve_owner(&ready?, &cancel).await?;
        Ok(ExecutionOutcome::new(0))
    };
    let foreground =
        run_foreground_operation_session(operation, cancel.clone(), ForegroundKind::Command).await;
    finish_foreground_operation(runtime, session, foreground).await
}

async fn run_operation_session(
    runtime: Runtime,
    session_spec: OperationSessionSpec,
    mut session: OperationSessionGuard,
    body: OperationBody,
    options: OperationExecutionOptions,
) -> anyhow::Result<ExecutionOutcome> {
    let foreground = if options.mode == OperationMode::Stream {
        let cancel = CancellationToken::new();
        let operation = execute_operation_session_body_cancelable(
            &runtime,
            session_spec,
            &mut session,
            body,
            options,
            cancel.clone(),
        );
        run_foreground_operation_session(operation, cancel, ForegroundKind::Command).await
    } else {
        let result =
            execute_operation_session_body(&runtime, session_spec, &mut session, body, options)
                .await;
        let outcome = SessionOutcome::from_execution_result(&result);
        ForegroundOperationResult {
            result,
            outcome,
            cleanup_signals: None,
        }
    };
    finish_foreground_operation(runtime, session, foreground).await
}

async fn finish_foreground_operation(
    runtime: Runtime,
    session: OperationSessionGuard,
    foreground: ForegroundOperationResult,
) -> anyhow::Result<ExecutionOutcome> {
    let ForegroundOperationResult {
        result,
        outcome,
        cleanup_signals,
    } = foreground;
    if let Some(signals) = cleanup_signals {
        return finish_interrupted_operation_session(runtime, session, result, outcome, signals)
            .await;
    }
    runtime
        .finish_operation_session(session, result, outcome)
        .await
}

async fn run_operation_session_cancelable(
    runtime: Runtime,
    session_spec: OperationSessionSpec,
    mut session: OperationSessionGuard,
    body: OperationBody,
    options: OperationExecutionOptions,
    cancel: CancellationToken,
) -> anyhow::Result<ExecutionOutcome> {
    let result = execute_operation_session_body_cancelable(
        &runtime,
        session_spec,
        &mut session,
        body,
        options,
        cancel,
    )
    .await;
    let outcome = SessionOutcome::from_execution_result(&result);
    runtime
        .finish_operation_session(session, result, outcome)
        .await
}

enum ForegroundKind {
    Command,
    Copy,
}

async fn run_foreground_operation_session(
    operation: impl Future<Output = anyhow::Result<ExecutionOutcome>>,
    cancel: CancellationToken,
    kind: ForegroundKind,
) -> ForegroundOperationResult {
    tokio::pin!(operation);
    let mut signals = match ForegroundSignalListener::new() {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "foreground signal handling disabled; operation will use default teardown"
            );
            let result = operation.await;
            let outcome = SessionOutcome::from_execution_result(&result);
            return ForegroundOperationResult {
                result,
                outcome,
                cleanup_signals: None,
            };
        }
    };
    tokio::select! {
        biased;
        result = &mut operation => {
            let outcome = SessionOutcome::from_execution_result(&result);
            ForegroundOperationResult {
                result,
                outcome,
                cleanup_signals: None,
            }
        }
        signal = signals.recv() => {
            tracing::info!(
                signal = signal.name,
                exit_code = signal.exit_code(),
                "foreground operation canceled"
            );
            cancel.cancel();
            let result = tokio::select! {
                biased;
                result = &mut operation => result,
                second = signals.recv() => {
                    tracing::warn!(
                        signal = second.name,
                        exit_code = second.exit_code(),
                        "foreground cleanup interrupted by a second signal"
                    );
                    std::process::exit(second.exit_code());
                }
            };
            let interrupted = ExecutionOutcome::new(signal.exit_code());
            let (result, outcome) = match kind {
                ForegroundKind::Command => (result.map(|_| interrupted), SessionOutcome::Canceled),
                // The codec reports cancellation as an error. Keep the signal
                // exit code and preserve a workspace with cleanup = "success".
                ForegroundKind::Copy => (Ok(interrupted), SessionOutcome::Failure),
            };
            ForegroundOperationResult {
                result,
                outcome,
                cleanup_signals: Some(signals),
            }
        }
    }
}

struct ForegroundOperationResult {
    result: anyhow::Result<ExecutionOutcome>,
    outcome: SessionOutcome,
    cleanup_signals: Option<ForegroundSignalListener>,
}

async fn finish_interrupted_operation_session(
    runtime: Runtime,
    session: OperationSessionGuard,
    result: anyhow::Result<ExecutionOutcome>,
    outcome: SessionOutcome,
    mut signals: ForegroundSignalListener,
) -> anyhow::Result<ExecutionOutcome> {
    let cleanup = runtime.finish_operation_session(session, result, outcome);
    tokio::pin!(cleanup);
    tokio::select! {
        biased;
        result = &mut cleanup => result,
        signal = signals.recv() => {
            tracing::warn!(
                signal = signal.name,
                exit_code = signal.exit_code(),
                "foreground cleanup interrupted by a second signal"
            );
            std::process::exit(signal.exit_code());
        }
    }
}

async fn execute_operation_session_body(
    runtime: &Runtime,
    session_spec: OperationSessionSpec,
    session: &mut OperationSessionGuard,
    body: OperationBody,
    options: OperationExecutionOptions,
) -> anyhow::Result<ExecutionOutcome> {
    let prepared = prepare_operation_session_body(
        runtime,
        session_spec,
        session,
        body,
        options.mode,
        None,
        None,
    )
    .await?;
    exec_container_command_with_options(runtime, &prepared.exec_spec, options).await
}

async fn execute_operation_session_body_cancelable(
    runtime: &Runtime,
    session_spec: OperationSessionSpec,
    session: &mut OperationSessionGuard,
    body: OperationBody,
    options: OperationExecutionOptions,
    cancel: CancellationToken,
) -> anyhow::Result<ExecutionOutcome> {
    if cancel.is_cancelled() {
        return Ok(ExecutionOutcome::canceled(None));
    }
    let prepared = match prepare_operation_session_body(
        runtime,
        session_spec,
        session,
        body,
        options.mode,
        Some(&cancel),
        None,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) if super::identity_token::is_canceled(&error) => {
            return Ok(ExecutionOutcome::canceled(None));
        }
        Err(error) => return Err(error),
    };
    if cancel.is_cancelled() {
        return Ok(ExecutionOutcome::canceled(None));
    }
    exec_container_command_with_cancel(runtime, &prepared.exec_spec, options, Some(cancel)).await
}

async fn prepare_operation_session_body(
    runtime: &Runtime,
    session_spec: OperationSessionSpec,
    session: &mut OperationSessionGuard,
    body: OperationBody,
    mode: OperationMode,
    cancel: Option<&CancellationToken>,
    upload: Option<&Path>,
) -> anyhow::Result<PreparedCommand> {
    let (marker, ready_result) = runtime
        .begin_ready_copy_session(
            session_spec.kind(),
            session_spec.uses_launch_marker(),
            cancel,
            upload,
        )
        .await?;
    session.session = Some(marker);
    let ready = ready_result?;
    runtime
        .hold_operation_agent_session(session, session_spec.kind())
        .await?;
    body.prepare(runtime, ready, mode).await
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ForegroundCancelSignal {
    name: &'static str,
    number: i32,
}

impl ForegroundCancelSignal {
    pub(super) fn exit_code(self) -> i32 {
        128 + self.number
    }
}

#[cfg(unix)]
pub(super) struct ForegroundSignalListener {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ForegroundSignalListener {
    pub(super) fn new() -> anyhow::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).context("register SIGINT handler")?,
            terminate: signal(SignalKind::terminate()).context("register SIGTERM handler")?,
            hangup: signal(SignalKind::hangup()).context("register SIGHUP handler")?,
        })
    }

    pub(super) async fn recv(&mut self) -> ForegroundCancelSignal {
        tokio::select! {
            _ = self.interrupt.recv() => {
                ForegroundCancelSignal {
                    name: "SIGINT",
                    number: libc::SIGINT,
                }
            },
            _ = self.terminate.recv() => {
                ForegroundCancelSignal {
                    name: "SIGTERM",
                    number: libc::SIGTERM,
                }
            },
            _ = self.hangup.recv() => {
                ForegroundCancelSignal {
                    name: "SIGHUP",
                    number: libc::SIGHUP,
                }
            },
        }
    }
}

#[cfg(not(unix))]
pub(super) struct ForegroundSignalListener;

#[cfg(not(unix))]
impl ForegroundSignalListener {
    pub(super) fn new() -> anyhow::Result<Self> {
        Ok(Self)
    }

    pub(super) async fn recv(&mut self) -> ForegroundCancelSignal {
        if let Err(err) = tokio::signal::ctrl_c().await.context("wait for Ctrl-C") {
            tracing::warn!(error = %err, "failed while waiting for Ctrl-C");
        }
        const SIGINT_EXIT_SIGNAL_NUMBER: i32 = 2;
        ForegroundCancelSignal {
            name: "SIGINT",
            number: SIGINT_EXIT_SIGNAL_NUMBER,
        }
    }
}

enum OperationBody {
    Run {
        cwd: Option<String>,
        command: Vec<String>,
    },
    Launch {
        launch: LaunchConfig,
        resolved_vars: BTreeMap<String, String>,
        args: LaunchPassthroughArgs,
    },
}

impl OperationBody {
    async fn prepare(
        self,
        runtime: &Runtime,
        ready: ReadyStatus,
        mode: OperationMode,
    ) -> anyhow::Result<PreparedCommand> {
        match self {
            Self::Run { cwd, command } => {
                let cwd = cwd
                    .as_deref()
                    .map(|cwd| paths::expand_home(&runtime.identity.container_home, cwd));
                let exec_spec =
                    final_container_exec_spec(runtime, command, cwd, runtime.session_env()?, mode);
                Ok(PreparedCommand {
                    #[cfg(not(feature = "peer"))]
                    ready,
                    exec_spec,
                })
            }
            Self::Launch {
                launch,
                resolved_vars,
                args,
            } => {
                let container_pid = ready.container_pid.map(|pid| pid.to_string());
                let vars = launch_template_vars(runtime, &resolved_vars, container_pid.as_deref());
                ensure_launch_templates_supported(runtime, &launch, container_pid.as_deref())?;
                let launch_env = render_template_map(&launch.env, &vars)?;
                run_launch_steps(runtime, &launch, &vars, &launch_env).await?;
                let env = launch_final_env(&runtime.session_env()?, &launch_env);
                let cwd = render_launch_cwd(
                    launch.cwd.as_deref(),
                    &vars,
                    runtime.identity.container_home.as_path(),
                )?;
                let command = render_launch_command(&launch.command, &vars, &args)?;
                let exec_spec = final_container_exec_spec(runtime, command, cwd, env, mode);
                Ok(PreparedCommand {
                    #[cfg(not(feature = "peer"))]
                    ready,
                    exec_spec,
                })
            }
        }
    }
}

pub(super) fn render_launch_command(
    command: &[String],
    vars: &template::Vars,
    args: &LaunchPassthroughArgs,
) -> anyhow::Result<Vec<String>> {
    let mut rendered = Vec::new();
    for arg in command {
        if arg == "{args}" {
            rendered.extend(args.as_slice().iter().cloned());
        } else {
            rendered.push(template::render(arg, vars)?);
        }
    }
    Ok(rendered)
}

#[cfg(not(feature = "peer"))]
pub(super) struct PreparedExecution {
    runtime: Runtime,
    session: OperationSessionGuard,
    prepared: PreparedCommand,
}

#[cfg(not(feature = "peer"))]
impl PreparedExecution {
    pub(super) fn ready(&self) -> &ReadyStatus {
        &self.prepared.ready
    }

    pub(super) fn exec_spec(&self) -> &ContainerExecSpec {
        &self.prepared.exec_spec
    }

    pub(super) fn launch_name(&self) -> Option<&str> {
        self.runtime.identity.launch_name.as_deref()
    }

    pub(super) fn spawn_pty(&self, size: ContainerPtySize) -> anyhow::Result<ContainerPtySession> {
        self.runtime
            .container_runtime
            .exec_pty(self.exec_spec(), size)
    }

    pub(super) async fn finish<T>(
        self,
        result: anyhow::Result<T>,
        outcome: SessionOutcome,
    ) -> anyhow::Result<T> {
        let Self {
            runtime,
            session,
            prepared: _,
        } = self;
        runtime
            .finish_operation_session(session, result, outcome)
            .await
    }
}

struct PreparedCommand {
    #[cfg(not(feature = "peer"))]
    ready: ReadyStatus,
    exec_spec: ContainerExecSpec,
}

pub(super) fn detach_discard_options() -> OperationExecutionOptions {
    OperationExecutionOptions {
        mode: OperationMode::Detach,
        output: OutputSelection {
            stdout: false,
            stderr: false,
        },
    }
}

impl Runtime {
    fn begin_operation_session(&self) -> OperationSessionGuard {
        OperationSessionGuard {
            session: None,
            agent_session: None,
        }
    }

    async fn hold_operation_agent_session(
        &self,
        session: &mut OperationSessionGuard,
        kind: &str,
    ) -> anyhow::Result<()> {
        session.agent_session = self.agent_session_hold(kind).await?;
        Ok(())
    }

    async fn finish_operation_session<T>(
        &self,
        mut session: OperationSessionGuard,
        result: anyhow::Result<T>,
        outcome: SessionOutcome,
    ) -> anyhow::Result<T> {
        drop(session.agent_session.take());
        let Some(marker) = session.session.take() else {
            return result;
        };
        self.finish_post_session(marker, result, outcome).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_launch_command_splices_passthrough_args_verbatim() {
        let vars = BTreeMap::from([("var.mode".into(), "safe".into())]);
        let args = LaunchPassthroughArgs::from_strings(vec![
            "{var.mode}".into(),
            "{args}".into(),
            "--literal".into(),
        ])
        .unwrap();

        let rendered = render_launch_command(
            &[
                "agent-pack".into(),
                "run".into(),
                "{var.mode}".into(),
                "{args}".into(),
                "--after".into(),
            ],
            &vars,
            &args,
        )
        .unwrap();

        assert_eq!(
            rendered,
            [
                "agent-pack",
                "run",
                "safe",
                "{var.mode}",
                "{args}",
                "--literal",
                "--after"
            ]
        );
    }

    #[test]
    fn render_launch_command_removes_sentinel_for_empty_passthrough_args() {
        let rendered = render_launch_command(
            &[
                "agent-pack".into(),
                "run".into(),
                "{args}".into(),
                "--after".into(),
            ],
            &BTreeMap::new(),
            &LaunchPassthroughArgs::default(),
        )
        .unwrap();

        assert_eq!(rendered, ["agent-pack", "run", "--after"]);
    }
}
