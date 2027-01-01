//! One supervisor owns a bounded set of ephemeral build sessions. Runtime I/O
//! always happens outside the admission lock. A viewer never owns the job.
mod backend;
mod client;
pub(super) use client::{client_admission, client_request, dispatch, is_remote, read_frame};
mod net;

#[cfg(test)]
pub(super) async fn serve_test_listener(listener: tokio::net::TcpListener, app: axum::Router) {
    net::serve(listener, app, None, CancellationToken::new())
        .await
        .unwrap();
}
mod output;
mod podman;
mod policy;
mod store;
#[cfg(test)]
mod tests;
mod transfer;
mod web;

use crate::{
    config::{GatewayConfig, PeerBackend},
    paths::UserContext,
};
use anyhow::{Context, Result, ensure};
use backend::{Guest, Pin, Process};
use output::Output;
pub(super) use policy::Settings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::Store;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const MAX_OPS: usize = 256;
const SESSION_PAGE: usize = 128;
const RECEIPT_TIME: u64 = 24 * 60 * 60;
const MAX_OUTPUT: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Starting,
    Ready,
    Busy,
    Closing,
    Terminated,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    Exited,
    Cancelled,
    Unknown,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Operation {
    operation_id: String,
    kind: String,
    started_at: u64,
    status: Status,
    exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ack: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    caller: String,
    session_id: String,
    profile: String,
    instance: String,
    target: String,
    pin: Pin,
    state: Phase,
    operations: Vec<Operation>,
    expires_at: u64,
    idle_until: u64,
    closed_at: Option<u64>,
    reason: Option<String>,
}

impl Record {
    fn deadline(&self) -> u64 {
        if self.state == Phase::Ready {
            self.expires_at.min(self.idle_until)
        } else {
            self.expires_at
        }
    }

    fn view(&self) -> Value {
        let deadline = self.deadline();
        let discarded = match self.state {
            Phase::Closing | Phase::Terminated if self.reason.as_deref() == Some("restart") => {
                "discarded_by_restart"
            }
            Phase::Closing | Phase::Terminated => "discarded",
            Phase::Starting => "pending",
            _ => "available",
        };
        json!({"session_id":self.session_id, "profile":self.profile, "instance":self.instance,
            "backend":self.pin.backend(),"state":self.state, "cleanup_pending":self.state==Phase::Closing, "reason":self.reason,
            "revision":self.operations.len(), "operations":self.operations,
            "expires_at":self.expires_at, "deadline":deadline, "closed_at":self.closed_at,
            "artifacts":discarded,"output":discarded})
    }

    fn current(&mut self) -> Option<&mut Operation> {
        self.operations
            .last_mut()
            .filter(|op| op.status == Status::Running)
    }
}

struct Session {
    record: Record,
    guest: Option<Guest>,
    output: Option<(String, Output)>,
    cancel: CancellationToken,
    // A launch, command or retirement task may still be draining after stop.
    working: bool,
    retry_after: Instant,
}

impl Session {
    fn new(record: Record) -> Self {
        Self {
            record,
            guest: None,
            output: None,
            cancel: CancellationToken::new(),
            working: false,
            retry_after: Instant::now(),
        }
    }

    fn recover(&mut self) {
        if let Some(op) = self.record.current() {
            op.status = Status::Unknown;
        }
        self.close("restart");
    }

    fn close(&mut self, reason: &str) {
        if matches!(self.record.state, Phase::Terminated | Phase::Closing) {
            return;
        }
        self.record.reason = Some(reason.to_owned());
        self.record.state = Phase::Closing;
        self.cancel.cancel();
        if let Some((_, tail)) = self.output.take() {
            tail.clear();
        }
    }

    fn finish(&mut self, store: &Store, idle: Duration, result: Result<Outcome>) {
        self.working = false;
        let op = self
            .record
            .current()
            .expect("operation holds exclusive admission");
        match result {
            Ok(outcome) => {
                op.status = Status::Exited;
                op.exit_code = Some(outcome.code);
                op.ack = outcome.ack;
                if !self.cancel.is_cancelled() {
                    self.record.state = Phase::Ready;
                    self.record.idle_until = now().saturating_add(idle.as_secs());
                }
            }
            Err(error) => {
                tracing::warn!(%error,"peer operation did not settle");
                // Mark cancellation confirmed only after removing this guest.
                if let Some(limit) = error.downcast_ref::<Limit>() {
                    self.close(limit.reason());
                } else if backend::did_not_start(&error) {
                    self.close("not_started");
                } else if !self.cancel.is_cancelled() {
                    op.status = Status::Unknown;
                    self.close("operation_failed");
                }
            }
        }
        if let Err(error) = self.persist(store) {
            // A status lookup must never acknowledge a result that we could
            // not journal. Retirement may retry storage before the next restart.
            if let Some(op) = self.record.operations.last_mut() {
                op.status = Status::Unknown;
                op.exit_code = None;
                op.ack = None;
            }
            tracing::error!(%error,"saving operation result");
            return;
        }
        if let Some((id, output)) = &self.output
            && let Some(op) = self.record.operations.last()
            && op.operation_id == *id
        {
            output.finish(json!(op));
        }
    }

    fn persist(&mut self, store: &Store) -> Result<()> {
        if let Err(e) = store.save(&self.record) {
            self.close("storage");
            return Err(e);
        }
        Ok(())
    }
}

struct Registry {
    store: Store,
    sessions: HashMap<String, Session>,
    draining: bool,
}

struct Owner {
    workspaces: super::http::Workspaces,
    cfg: GatewayConfig,
    settings: Settings,
    registry: Mutex<Registry>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug)]
enum Error {
    Bad,
    Denied,
    Missing,
    Conflict,
    Capacity,
    Expired,
    Unavailable,
}
type Reply<T> = Result<T, Error>;

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        tracing::warn!(%error,"peer session unavailable");
        Self::Unavailable
    }
}

#[derive(Clone, Copy)]
struct Limits {
    lifetime: Duration,
    idle: Duration,
    command: Duration,
}

impl Owner {
    // Server limits are ceilings across all profiles. A provider can impose
    // an earlier deadline on a single target.
    fn limits(&self, target: &str) -> Limits {
        let mut limits = Limits {
            lifetime: self.settings.max_lifetime,
            idle: self.settings.idle_timeout,
            command: self.settings.command_timeout,
        };
        if let Some(m) = self.cfg.modal_targets().get(target) {
            limits.lifetime = limits.lifetime.min(m.max_lifetime);
            limits.idle = limits.idle.min(m.idle_timeout).min(limits.lifetime);
            limits.command = limits.command.min(m.exec_timeout).min(limits.lifetime);
        }
        limits
    }

    fn open(cfg: GatewayConfig, settings: Settings, root: &std::path::Path) -> Result<Arc<Self>> {
        settings.validate(&cfg)?;
        let (store, records) = Store::open(root)?;
        let mut sessions = HashMap::new();
        // Never dispatch an operation from the journal. A launcher may already
        // have acted by the time its exit receipt was lost.
        for record in records {
            let key = store::key(&record.caller, &record.session_id);
            let mut session = Session::new(record);
            if session.record.state != Phase::Terminated {
                session.recover();
                session.persist(&store)?;
            }
            sessions.insert(key, session);
        }
        Ok(Arc::new(Self {
            workspaces: Default::default(),
            cfg,
            settings,
            registry: Mutex::new(Registry {
                store,
                sessions,
                draining: false,
            }),
        }))
    }

    fn create(
        self: &Arc<Self>,
        caller: &str,
        id: &str,
        profile: &str,
        backend: PeerBackend,
    ) -> Reply<Value> {
        let caller_policy = self.settings.callers.get(caller).ok_or(Error::Denied)?;
        if !caller_policy.profiles.iter().any(|p| p == profile) {
            return Err(Error::Denied);
        }
        let target = self
            .settings
            .profiles
            .get(profile)
            .filter(|p| p.backend == backend)
            .ok_or(Error::Denied)?
            .target
            .clone();
        let key = store::key(caller, id);
        let mut registry = self.registry.lock().unwrap();
        if registry.draining {
            return Err(Error::Unavailable);
        }
        if let Some(s) = registry.sessions.get(&key) {
            if s.record.profile != profile || s.record.pin.backend() != backend {
                return Err(Error::Conflict);
            }
            return Ok(s.record.view());
        }
        let mut total = 0;
        let mut own = 0;
        for s in registry
            .sessions
            .values()
            .filter(|s| s.record.state != Phase::Terminated)
        {
            total += 1;
            own += usize::from(s.record.caller == caller);
        }
        if total >= self.settings.max_sessions || own >= caller_policy.max_sessions {
            return Err(Error::Capacity);
        }
        let instance = crate::random::random_hex(16)?;
        let pin = Pin::reserve(&self.cfg, backend, &target, &instance)?;
        let record = Record {
            caller: caller.into(),
            session_id: id.into(),
            profile: profile.into(),
            instance: instance.clone(),
            target: target.clone(),
            pin: pin.clone(),
            state: Phase::Starting,
            operations: Vec::new(),
            expires_at: now().saturating_add(self.limits(&target).lifetime.as_secs()),
            idle_until: 0,
            closed_at: None,
            reason: None,
        };
        if !registry.store.reserve(&record)? {
            return Err(Error::Expired);
        }
        let view = record.view();
        let mut session = Session::new(record);
        let cancel = session.cancel.clone();
        session.working = true;
        registry.sessions.insert(key.clone(), session);
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let result = pin
                .create(&owner.cfg, &target, &instance, cancel, |pin| {
                    let mut registry = owner.registry.lock().unwrap();
                    let Registry {
                        store, sessions, ..
                    } = &mut *registry;
                    let s = sessions.get_mut(&key).unwrap();
                    s.record.pin = pin;
                    s.persist(store)?;
                    ensure!(!s.cancel.is_cancelled(), "startup cancelled");
                    Ok(())
                })
                .await;
            owner.complete_start(&key, result);
        });
        Ok(view)
    }

    fn complete_start(&self, key: &str, result: Result<Guest>) {
        let mut registry = self.registry.lock().unwrap();
        let Registry {
            store, sessions, ..
        } = &mut *registry;
        let s = sessions.get_mut(key).unwrap();
        s.working = false;
        match result {
            Ok(guest) => {
                s.guest = Some(guest);
                if !s.cancel.is_cancelled() {
                    s.record.state = Phase::Ready;
                    s.record.idle_until =
                        now().saturating_add(self.limits(&s.record.target).idle.as_secs());
                }
            }
            Err(error) => {
                tracing::warn!(%error,"peer start failed");
                s.close("startup");
            }
        }
        if let Err(error) = s.persist(store) {
            tracing::error!(%error,"saving startup result");
        }
    }

    fn stop(&self, key: &str, instance: &str, operation: Option<&str>) -> Reply<Value> {
        let mut registry = self.registry.lock().unwrap();
        let Registry {
            store, sessions, ..
        } = &mut *registry;
        let s = sessions.get_mut(key).ok_or(Error::Missing)?;
        if s.record.instance != instance {
            return Err(Error::Conflict);
        }
        if let Some(id) = operation {
            if !s.record.current().is_some_and(|op| op.operation_id == id) {
                return Err(Error::Conflict);
            }
            s.close("cancelled");
        } else {
            s.close("stopped");
        }
        s.persist(store)?;
        Ok(s.record.view())
    }

    // Only active sessions are discoverable. A closed session can still be
    // queried by its original ID while the receipt remains available.
    fn inventory(&self, caller: &str, profile: Option<&str>, after: &str) -> Value {
        let grants = &self.settings.callers[caller].profiles;
        let registry = self.registry.lock().unwrap();
        let mut live: Vec<_> = registry
            .sessions
            .values()
            .map(|s| &s.record)
            .filter(|r| {
                r.caller == caller
                    && r.state != Phase::Terminated
                    && grants.contains(&r.profile)
                    && profile.is_none_or(|p| p == r.profile)
                    && r.session_id.as_str() > after
            })
            .collect();
        live.sort_unstable_by_key(|r| &r.session_id);
        let next = (live.len() > SESSION_PAGE).then(|| live[SESSION_PAGE - 1].session_id.as_str());
        let sessions: Vec<_> = live
            .iter()
            .take(SESSION_PAGE)
            .map(|r| {
                json!({
                    "session_id": r.session_id,
                    "profile": r.profile,
                    "backend": r.pin.backend(),
                    "state": r.state,
                    "deadline": r.deadline(),
                    "cleanup_pending": r.state == Phase::Closing,
                    "operation_id": r.operations.last().map(|op| &op.operation_id)
                })
            })
            .collect();
        json!({"sessions":sessions,"next":next})
    }

    fn inspect<T>(&self, key: &str, f: impl FnOnce(&Session) -> Reply<T>) -> Reply<T> {
        let registry = self.registry.lock().unwrap();
        let s = registry.sessions.get(key).ok_or(Error::Missing)?;
        // Stored receipts survive service and caller policy changes.
        if !self
            .settings
            .callers
            .get(&s.record.caller)
            .is_some_and(|c| c.profiles.contains(&s.record.profile))
        {
            return Err(Error::Denied);
        }
        f(s)
    }

    // All mutating requests pass the same check, including transfers. No
    // side effect precedes recording the client ID and advancing the revision.
    fn admit(&self, key: &str, request: &Admission, kind: &str) -> Reply<Job> {
        let mut registry = self.registry.lock().unwrap();
        let Registry {
            store,
            sessions,
            draining,
        } = &mut *registry;
        if *draining {
            return Err(Error::Unavailable);
        }
        let s = sessions.get_mut(key).ok_or(Error::Missing)?;
        let r = &mut s.record;
        if r.instance != request.instance
            || r.state != Phase::Ready
            || r.operations.len() != request.revision
            || r.operations
                .iter()
                .any(|op| op.operation_id == request.operation_id)
        {
            return Err(Error::Conflict);
        }
        if now() >= r.expires_at.min(r.idle_until) {
            return Err(Error::Expired);
        }
        let limit = if kind == "download" {
            MAX_OPS
        } else {
            MAX_OPS - 16
        };
        if r.operations.len() >= limit {
            return Err(Error::Capacity);
        }
        let guest = s.guest.clone().ok_or(Error::Unavailable)?;
        let timeout = self.limits(&r.target).command;
        r.state = Phase::Busy;
        r.operations.push(Operation {
            operation_id: request.operation_id.clone(),
            kind: kind.into(),
            started_at: now(),
            status: Status::Running,
            exit_code: None,
            ack: None,
        });
        s.persist(store)?;
        s.working = true;
        let output = if kind == "command" {
            let tail = Output::new();
            if let Some((_, previous)) = s
                .output
                .replace((request.operation_id.clone(), tail.clone()))
            {
                previous.clear();
            }
            Some(tail)
        } else {
            None
        };
        Ok(Job {
            operation: request.operation_id.clone(),
            timeout,
            guest,
            output,
            cancel: s.cancel.clone(),
        })
    }

    fn submit(
        self: &Arc<Self>,
        key: String,
        request: Admission,
        command: policy::Command,
    ) -> Reply<Value> {
        let profile = self.inspect(&key, |s| Ok(s.record.profile.clone()))?;
        let policy = self.settings.profiles.get(&profile).ok_or(Error::Denied)?;
        match &command {
            policy::Command::Run { .. } if !policy.allows("run") => return Err(Error::Denied),
            policy::Command::Launch { name, .. } if !policy.launches.contains(name) => {
                return Err(Error::Denied);
            }
            _ => {}
        }
        let (argv, cwd) = policy::command(&self.cfg, policy, command).map_err(|_| Error::Bad)?;
        let job = self.admit(&key, &request, "command")?;
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let result = job.run(argv, cwd).await;
            drop(job);
            owner.complete(&key, result);
        });
        Ok(
            json!({"operation_id":request.operation_id,"revision":request.revision+1,"status":"accepted"}),
        )
    }

    fn complete(&self, key: &str, result: Result<Outcome>) {
        let mut registry = self.registry.lock().unwrap();
        let Registry {
            store, sessions, ..
        } = &mut *registry;
        let s = sessions.get_mut(key).unwrap();
        s.finish(store, self.limits(&s.record.target).idle, result);
    }

    fn sweep(self: &Arc<Self>, drain: bool) -> bool {
        let mut registry = self.registry.lock().unwrap();
        registry.draining |= drain;
        let Registry {
            sessions, store, ..
        } = &mut *registry;
        let mut empty = true;
        sessions.retain(|key, s| {
            if s.record.state == Phase::Terminated {
                return !s.record.closed_at.is_some_and(|at| {
                    now().saturating_sub(at) >= RECEIPT_TIME && store.expire(&s.record).is_ok()
                });
            }
            empty = false;
            if drain {
                s.close("shutdown");
            } else if now() >= s.record.expires_at {
                s.close("expired");
            } else if s.record.state == Phase::Ready && now() >= s.record.idle_until {
                s.close("idle");
            }
            if s.record.state != Phase::Closing
                || s.working
                || s.retry_after > Instant::now()
                || s.guest.as_mut().is_some_and(Guest::in_use)
            {
                return true;
            }
            s.working = true;
            s.retry_after = Instant::now() + Duration::from_secs(5);
            if let Err(error) = s.persist(store) {
                tracing::error!(%error,"saving pending cleanup");
            }
            let owner = Arc::clone(self);
            let target = s.record.target.clone();
            let instance = s.record.instance.clone();
            let pin = s.record.pin.clone();
            let key = key.clone();
            let guest = s.guest.take();
            tokio::spawn(async move {
                drop(guest);
                // Retire checks the engine, directory and creation pin. A policy
                // change alone must never prevent cleaning up an old guest.
                let result = pin
                    .retire(&owner.cfg, &target, &instance, |pin| {
                        let mut registry = owner.registry.lock().unwrap();
                        let Registry {
                            store, sessions, ..
                        } = &mut *registry;
                        let session = sessions.get_mut(&key).unwrap();
                        session.record.pin = pin;
                        session.persist(store)
                    })
                    .await;
                let mut registry = owner.registry.lock().unwrap();
                let Registry {
                    sessions, store, ..
                } = &mut *registry;
                let s = sessions.get_mut(&key).unwrap();
                s.working = false;
                if let Err(error) = result {
                    tracing::warn!(%error,"peer cleanup pending");
                    return;
                }
                if let Some(op) = s.record.current() {
                    op.status = Status::Cancelled
                }
                s.record.state = Phase::Terminated;
                s.record.closed_at = Some(now());
                if let Err(error) = store.save(&s.record) {
                    s.record.state = Phase::Closing;
                    s.record.closed_at = None;
                    tracing::error!(%error,"saving removal receipt");
                }
            });
            true
        });
        empty
    }

    async fn supervise(self: Arc<Self>, shutdown: CancellationToken) {
        let mut timer = tokio::time::interval(Duration::from_millis(250));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=timer.tick()=>{self.sweep(false);}
                _=shutdown.cancelled()=>break
            }
        }
        while !self.sweep(true) {
            timer.tick().await;
        }
    }
}

#[derive(Deserialize)]
struct Admission {
    instance: String,
    revision: usize,
    operation_id: String,
}

struct Job {
    guest: Guest,
    operation: String,
    timeout: Duration,
    output: Option<Output>,
    cancel: CancellationToken,
}

#[derive(Debug)]
enum Limit {
    Timeout,
    Output,
}

impl Limit {
    fn reason(&self) -> &'static str {
        match self {
            Self::Timeout => "command_timeout",
            Self::Output => "output_limit",
        }
    }
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for Limit {}

struct Outcome {
    code: i32,
    ack: Option<String>,
}

impl Job {
    async fn run(&self, argv: Vec<String>, cwd: Option<PathBuf>) -> Result<Outcome> {
        ensure!(!self.cancel.is_cancelled(), "cancelled before start");
        let Process {
            mut stdout,
            mut stderr,
            mut exit,
            ..
        } = self.guest.spawn(&self.operation, argv, cwd, false).await?;
        let output = self.output.as_ref().context("no output monitor")?;
        let mut out = [0u8; 16384];
        let mut err = [0u8; 16384];
        let mut total = 0u64;
        let mut read_out = true;
        let mut read_err = true;
        let wait = async {
            while read_out || read_err {
                let (error, n) = tokio::select! {
                    result=stdout.read(&mut out),if read_out=>(false,result?),
                    result=stderr.read(&mut err),if read_err=>(true,result?),
                };
                if n == 0 {
                    if error {
                        read_err = false;
                    } else {
                        read_out = false;
                    }
                    continue;
                }
                total += n as u64;
                ensure!(total <= MAX_OUTPUT, Limit::Output);
                output.push(error, if error { &err[..n] } else { &out[..n] });
            }
            let code = exit.wait().await?;
            Ok(Outcome { code, ack: None })
        };
        tokio::select! {
            biased;
            _=self.cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")),
            _=tokio::time::sleep(self.timeout)=>Err(Limit::Timeout.into()),
            result=wait=>result,
        }
    }
}

fn settings(cfg: &GatewayConfig) -> Result<Option<Settings>> {
    cfg.http
        .table()
        .map(|v| v.clone().try_into().context("invalid HTTP settings"))
        .transpose()
}

pub(super) fn validate(cfg: &GatewayConfig) -> Result<()> {
    if let Some(settings) = settings(cfg)? {
        settings.validate(cfg)?;
    }
    Ok(())
}

pub(super) async fn serve(cfg: GatewayConfig) -> Result<()> {
    let settings = settings(&cfg)?.context("http listener is disabled in config, supply [http]")?;
    let owner = Owner::open(cfg, settings, &UserContext::current()?.state_dir())?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = tokio::net::TcpListener::bind(owner.settings.listen).await?;
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let signal = tokio::spawn(async move {
        tokio::select! { _=term.recv()=>(), _=tokio::signal::ctrl_c()=>() }
        shutdown.cancel();
    });
    let result = serve_listener(owner, listener, stop).await;
    signal.abort();
    result
}

async fn serve_listener(
    owner: Arc<Owner>,
    listener: tokio::net::TcpListener,
    stop: CancellationToken,
) -> Result<()> {
    let tls = owner
        .settings
        .tls
        .as_ref()
        .map(|tls| (tls.cert_chain.as_path(), tls.private_key.as_path()));
    let router = web::routes(owner.clone())?;
    owner.sweep(false);
    let worker = tokio::spawn(owner.clone().supervise(stop.clone()));
    let serve = async {
        let result = net::serve(listener, router, tls, stop.clone()).await;
        stop.cancel();
        result
    };
    let drain = async {
        stop.cancelled().await;
        tokio::time::timeout(SHUTDOWN_GRACE, async {
            let (_, result) = tokio::join!(owner.workspaces.shutdown(), worker);
            result
        })
        .await
        .context("cleanup pending, run reconcile for workspaces and restart for builds")?
        .context("build supervisor failed")
    };
    let (result, cleanup) = tokio::join!(serve, drain);
    cleanup?;
    result
}
