//! One SDK helper and one control channel per operation. A successful
//! preflight never grants an implicit right to create or execute anything.
mod helper;
mod pump;
mod wire;

use super::super::execution::ForegroundSignalListener;
use crate::config::{ModalConfig, ModalTarget, ResourcePlan};
use anyhow::Result;
use helper::Helper;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::File;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
pub(super) use wire::State;
use wire::{Reply, send};

const QUERY: Duration = Duration::from_secs(30);
const ACK_GRACE: Duration = Duration::from_secs(2);
// Closing the channel cancels a create request that is already in flight. Its
// outcome may then never become known, so wait longer for the sandbox ID.
const CREATE_DRAIN: Duration = Duration::from_secs(5);
const UPLOAD_DRAIN: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct Failure {
    category: &'static str,
    stage: &'static str,
    signal_exit: Option<i32>,
    observed_exit: Option<i32>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Modal {} failed ({})", self.stage, self.category)
    }
}
impl std::error::Error for Failure {}

fn fail(category: &'static str, stage: &'static str) -> anyhow::Error {
    Failure {
        category,
        stage,
        signal_exit: None,
        observed_exit: None,
    }
    .into()
}

fn invalid() -> anyhow::Error {
    fail("protocol", "control")
}

pub(super) fn category(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<Failure>()
        .map_or("unknown", |failure| failure.category)
}

pub(super) fn stage(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<Failure>().map(|failure| failure.stage)
}

pub(super) fn signal_exit(error: &anyhow::Error) -> Option<i32> {
    error
        .downcast_ref::<Failure>()
        .and_then(|failure| failure.signal_exit)
}

/// The helper confirmed a command's exit even though local delivery failed.
pub(super) fn observed_exit(error: &anyhow::Error) -> Option<i32> {
    error
        .downcast_ref::<Failure>()
        .and_then(|failure| failure.observed_exit)
}

pub(super) struct Bridge<'a> {
    controller: &'a ModalConfig,
    generation: &'a str,
    operation_id: &'a str,
    service: Option<&'a CancellationToken>,
}

pub(super) struct Command<'a> {
    pub sandbox_id: &'a str,
    pub argv: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub cwd: &'a str,
}

#[derive(Default)]
pub(in crate::gateway) struct Streams {
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
    pub cancel: CancellationToken,
    pub sender_failed: Option<CancellationToken>,
}

impl Streams {
    pub fn stdio() -> Self {
        Self::default()
    }
}

pub(super) struct Exit {
    pub exit_code: i32,
    pub stdin_eof: bool,
}

pub(super) enum Event<'a> {
    Prepared,
    Created(&'a str),
    ExecStarted(&'a str),
}

enum Operation<'a> {
    Create(&'a ModalTarget, &'a ResourcePlan, Duration),
    Exec(Command<'a>, Streams),
    Inspect(&'a str, Option<&'a str>),
    Recover,
    Ready(&'a str, Duration),
    Terminate(&'a str),
}

enum Outcome {
    State(State),
    Exit(Exit),
}

impl Outcome {
    fn state(self) -> Result<State> {
        match self {
            Self::State(state) => Ok(state),
            _ => Err(invalid()),
        }
    }
}

struct Deadline {
    end: Instant,
    signals: Option<ForegroundSignalListener>,
    cancel: CancellationToken,
    sender_failed: Option<CancellationToken>,
}

async fn signal_exit_code(signals: &mut Option<ForegroundSignalListener>) -> i32 {
    match signals {
        Some(signals) => signals.recv().await.exit_code(),
        None => std::future::pending().await,
    }
}

impl Deadline {
    // Cancellation of a future drops its local streams, but does not establish
    // that the provider stopped the command. Give an in-flight ID a short
    // chance to reach durable storage, never authorizing any further work.
    async fn wait<T>(
        &mut self,
        stage: &'static str,
        awaiting_id: bool,
        action: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::pin!(action);
        let mut signal_exit = tokio::select! {
            biased;
            code = signal_exit_code(&mut self.signals) => Some(code),
            _ = self.cancel.cancelled() => None,
            _ = sleep_until(self.end) => return Err(fail("timeout", stage)),
            result = &mut action => return result,
        };
        // A decoder may close its pipes first. Keep draining a prompt
        // command completion so the next operation can reuse this session.
        let draining = signal_exit.is_none() && stage == "stream";
        if awaiting_id || draining {
            // An upload may still have a whole SDK batch in flight when
            // the producer closes. Let the helper forward EOF once it drains.
            let grace = if draining
                && self
                    .sender_failed
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            {
                UPLOAD_DRAIN
            } else if stage == "create" && signal_exit.is_none() {
                CREATE_DRAIN
            } else {
                ACK_GRACE
            };
            let until = self.end.min(Instant::now() + grace);
            tokio::select! {
                biased;
                code = signal_exit_code(&mut self.signals) => signal_exit = Some(code),
                _ = sleep_until(until) => {}
                result = action => if draining { return result; }
            }
        }
        Err(Failure {
            category: "interrupted",
            stage,
            signal_exit,
            observed_exit: None,
        }
        .into())
    }
}

impl<'a> Bridge<'a> {
    pub fn new(controller: &'a ModalConfig, generation: &'a str, operation_id: &'a str) -> Self {
        Self {
            controller,
            generation,
            operation_id,
            service: None,
        }
    }

    /// Calls from a service stop on its token. Process signals belong to the
    /// service as a whole, so these calls never listen for them.
    pub fn for_service(mut self, cancel: Option<&'a CancellationToken>) -> Self {
        self.service = cancel;
        self
    }

    pub async fn inspect(&self, sandbox_id: &str, process_id: Option<&str>) -> Result<State> {
        self.query(Operation::Inspect(sandbox_id, process_id)).await
    }

    pub async fn recover(&self) -> Result<State> {
        self.query(Operation::Recover).await
    }

    pub async fn ready(&self, sandbox_id: &str, budget: Duration) -> Result<State> {
        self.query(Operation::Ready(sandbox_id, budget)).await
    }

    pub async fn terminate(&self, sandbox_id: &str) -> Result<State> {
        self.query(Operation::Terminate(sandbox_id)).await
    }

    async fn query(&self, operation: Operation<'_>) -> Result<State> {
        self.call(operation, |_| Err(invalid())).await?.state()
    }

    pub async fn create(
        &self,
        target: &ModalTarget,
        resources: &ResourcePlan,
        budget: Duration,
        mut hook: impl FnMut(Event<'_>) -> Result<()>,
    ) -> Result<State> {
        self.call(Operation::Create(target, resources, budget), |event| {
            hook(event)?;
            Ok(target.max_lifetime)
        })
        .await?
        .state()
    }

    pub async fn exec(
        &self,
        job: Command<'_>,
        io: Streams,
        hook: impl FnMut(Event<'_>) -> Result<Duration>,
    ) -> Result<Exit> {
        match self.call(Operation::Exec(job, io), hook).await? {
            Outcome::Exit(exit) => Ok(exit),
            _ => Err(invalid()),
        }
    }

    fn request(&self, operation: &Operation<'_>) -> Result<Vec<u8>> {
        let config = self.controller;
        let (kind, body) = match operation {
            Operation::Create(target, resources, _) => {
                resources.validate().map_err(super::invalid_resources)?;
                (
                    "create",
                    json!({
                        "app":config.app, "app_id":config.app_id, "image":target.image,
                        "resources":resources, "workdir":target.workdir,
                        "block_network":!target.network_enabled,
                        "timeout":target.max_lifetime.as_secs(), "idle_timeout":target.idle_timeout.as_secs(),
                    }),
                )
            }
            Operation::Exec(job, _) => (
                "exec",
                json!({
                    "sandbox_id":job.sandbox_id, "argv":job.argv, "env":job.env, "cwd":job.cwd,
                }),
            ),
            Operation::Inspect(id, process) => {
                if process.is_some_and(|id| !wire::valid_process(id)) {
                    return Err(invalid());
                }
                ("inspect", json!({"sandbox_id": id,"process_id":process}))
            }
            Operation::Recover => ("recover", json!({"app":config.app,"app_id":config.app_id})),
            Operation::Ready(id, _) => ("ready", json!({"sandbox_id":id})),
            Operation::Terminate(id) => ("terminate", json!({"sandbox_id":id})),
        };
        if body
            .get("sandbox_id")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !wire::valid_sandbox(s))
        {
            return Err(invalid());
        }
        self.frame(kind, body)
    }

    async fn call(
        &self,
        operation: Operation<'_>,
        mut hook: impl FnMut(Event<'_>) -> Result<Duration>,
    ) -> Result<Outcome> {
        let budget = match &operation {
            Operation::Create(_, _, budget) | Operation::Ready(_, budget) => *budget,
            _ => QUERY,
        };
        if budget.is_zero() || budget > Duration::from_secs(300) {
            return Err(fail("timeout", "preflight"));
        }
        if !wire::valid_nonce(self.generation) || !wire::valid_nonce(self.operation_id) {
            return Err(invalid());
        }
        let (cancel, sender_failed) = match &operation {
            Operation::Exec(_, streams) => (streams.cancel.clone(), streams.sender_failed.clone()),
            // Cleanup has to outlive the request whose cancellation caused it.
            Operation::Recover | Operation::Terminate(_) => (CancellationToken::new(), None),
            _ => (self.service.cloned().unwrap_or_default(), None),
        };
        let signals = match self.service {
            Some(_) => None,
            None => Some(
                ForegroundSignalListener::new().map_err(|_| fail("unavailable", "preflight"))?,
            ),
        };
        let mut deadline = Deadline {
            end: Instant::now() + budget,
            cancel,
            sender_failed,
            signals,
        };
        // Reject oversized frames before helper startup, before durable intent.
        let request = self.request(&operation)?;
        let mut helper = Helper::spawn(self.controller)?;
        let result = async {
            let mutating = matches!(operation, Operation::Exec(..) | Operation::Create(..));
            deadline
                .wait("preflight", false, async {
                    let channel = &mut helper.channel;
                    send(channel, &self.frame("hello", json!({}))?).await?;
                    if !matches!(self.receive(channel).await?, Reply::Hello { .. }) {
                        return Err(invalid());
                    }
                    send(channel, &request).await?;
                    if mutating && !matches!(self.receive(channel).await?, Reply::Prepared {}) {
                        return Err(invalid());
                    }
                    Ok(())
                })
                .await?;
            let outcome = match operation {
                Operation::Exec(_, streams) => {
                    if deadline.cancel.is_cancelled() {
                        return Err(fail("interrupted", "preflight"));
                    }
                    let files = streams
                        .open()
                        .map_err(|_| fail("unavailable", "preflight"))?;
                    let pipes = helper.pipes.take().ok_or_else(invalid)?;
                    let budget = hook(Event::Prepared)?;
                    if budget.as_secs() == 0 || budget.as_secs() > 86_400 {
                        return Err(fail("invalid", "exec"));
                    }
                    deadline.end = Instant::now() + budget;
                    self.authorize(&mut helper, &mut deadline, budget.as_secs() + 5)
                        .await?;
                    deadline
                        .wait("exec", true, async {
                            let Reply::ExecStarted { process_id } =
                                self.receive(&mut helper.channel).await?
                            else {
                                return Err(invalid());
                            };
                            hook(Event::ExecStarted(&process_id))?;
                            Ok(())
                        })
                        .await?;
                    let exit = deadline
                        .wait("stream", false, async {
                            send(&mut helper.channel, &self.frame("recorded", json!({}))?).await?;
                            pump::stream(pipes, files, async {
                                let Reply::Complete(report) =
                                    self.receive(&mut helper.channel).await?
                                else {
                                    return Err(invalid());
                                };
                                // Include control EOF and clean helper exit in the
                                // same bounded drain as any failed local output.
                                helper.finish().await?;
                                Ok(report)
                            })
                            .await
                        })
                        .await?;
                    return Ok(Outcome::Exit(exit));
                }
                Operation::Create(..) => {
                    let lifetime = hook(Event::Prepared)?;
                    self.authorize(&mut helper, &mut deadline, lifetime.as_secs())
                        .await?;
                    let id = deadline
                        .wait("create", true, async {
                            let Reply::Created { sandbox_id } =
                                self.receive(&mut helper.channel).await?
                            else {
                                return Err(invalid());
                            };
                            hook(Event::Created(&sandbox_id))?;
                            Ok(sandbox_id)
                        })
                        .await?;
                    deadline
                        .wait(
                            "recorded",
                            false,
                            send(&mut helper.channel, &self.frame("recorded", json!({}))?),
                        )
                        .await?;
                    self.state(&mut helper, &mut deadline, Some(&id), false, "ready")
                        .await?
                }
                Operation::Inspect(id, process) => {
                    self.state(
                        &mut helper,
                        &mut deadline,
                        Some(id),
                        process.is_some(),
                        "inspect",
                    )
                    .await?
                }
                Operation::Ready(id, _) => {
                    self.state(&mut helper, &mut deadline, Some(id), false, "ready")
                        .await?
                }
                Operation::Recover => {
                    self.state(&mut helper, &mut deadline, None, false, "recover")
                        .await?
                }
                Operation::Terminate(id) => {
                    self.state(&mut helper, &mut deadline, Some(id), false, "terminate")
                        .await?
                }
            };
            deadline.wait("complete", false, helper.finish()).await?;
            Ok(outcome)
        }
        .await;
        if let Err(error) = &result {
            tracing::debug!(
                operation_id = self.operation_id,
                reason = category(error),
                stage = stage(error),
                "Modal helper failed"
            );
            helper.abort().await;
        }
        result
    }

    async fn authorize(
        &self,
        helper: &mut Helper,
        deadline: &mut Deadline,
        timeout: u64,
    ) -> Result<()> {
        let frame = self.frame("authorize", json!({"timeout":timeout}))?;
        deadline
            .wait("authorize", false, send(&mut helper.channel, &frame))
            .await
    }

    async fn state(
        &self,
        helper: &mut Helper,
        deadline: &mut Deadline,
        expected: Option<&str>,
        poll: bool,
        stage: &'static str,
    ) -> Result<Outcome> {
        let Reply::State(state) = deadline
            .wait(stage, false, self.receive(&mut helper.channel))
            .await?
        else {
            return Err(invalid());
        };
        Ok(Outcome::State(state.validate(expected, poll)?))
    }
}
