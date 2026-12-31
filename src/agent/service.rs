use crate::agent_control::ServiceStatus;
use crate::config::{
    EnvValue, HealthCheck, LoggingConfig, RestartPolicy, ServiceConfig, parse_duration,
};
use crate::health_probe::{JsonFieldCheck, check_json_fields, http_get};
use crate::process_security::child_command;
use crate::rotating_log::{RotationState, RotationStep};
use crate::service_enablement::UserMarker;
use crate::template::{self, Vars};
use crate::unix_account::passwd_by_name;
use access_identity::SensitiveBearer;
use anyhow::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::ffi::OsStr;
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, Instant, sleep};

use super::process::process_exists;
use super::relay::RelayControl;
use super::state::AgentState;

pub(super) struct ManagedService {
    pub(super) config: ServiceConfig,
    state_dir: PathBuf,
    logging: LoggingConfig,
    identity_token: Option<Arc<SensitiveBearer>>,
    core_limit: libc::rlim_t,
    pub(super) child: Mutex<Option<Child>>,
    pub(super) stopping: AtomicBool,
    restart_count: AtomicUsize,
    marker: Option<StdMutex<Result<UserMarker, String>>>,
    stopping_child: Mutex<Option<Child>>,
    stopping_pid: AtomicU32,
    lifecycle: AtomicU8,
    shutdown: Notify,
    pub(super) last_error: Mutex<Option<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Lifecycle {
    Disabled,
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Stopped,
}

impl Lifecycle {
    fn name(value: u8) -> &'static str {
        match value {
            value if value == Self::Disabled as u8 => "disabled",
            value if value == Self::Starting as u8 => "starting",
            value if value == Self::Running as u8 => "running",
            value if value == Self::Stopping as u8 => "stopping",
            value if value == Self::Exited as u8 => "exited",
            value if value == Self::Failed as u8 => "failed",
            _ => "stopped",
        }
    }
}

impl fmt::Debug for ManagedService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedService")
            .field("config", &self.config)
            .field("state_dir", &self.state_dir)
            .field("logging", &self.logging)
            .field(
                "identity_token",
                &self.identity_token.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

impl ManagedService {
    #[cfg(test)]
    pub(super) fn new(config: ServiceConfig, state_dir: PathBuf, logging: LoggingConfig) -> Self {
        Self::configured(config, state_dir, logging, None, 0)
    }

    pub(super) fn configured(
        config: ServiceConfig,
        state_dir: PathBuf,
        logging: LoggingConfig,
        identity_token: Option<Arc<SensitiveBearer>>,
        core_limit: libc::rlim_t,
    ) -> Self {
        let marker = config
            .enablement
            .as_ref()
            .map(|_| resolve_user_marker(&config).map_err(|err| err.to_string()));
        Self::with_marker(
            config,
            state_dir,
            logging,
            identity_token,
            core_limit,
            marker,
        )
    }

    fn with_marker(
        config: ServiceConfig,
        state_dir: PathBuf,
        logging: LoggingConfig,
        identity_token: Option<Arc<SensitiveBearer>>,
        core_limit: libc::rlim_t,
        marker: Option<Result<UserMarker, String>>,
    ) -> Self {
        let (lifecycle, error) = match marker.as_ref() {
            None => (Lifecycle::Stopped, None),
            Some(Ok(marker)) => match marker.present() {
                Ok(true) => (Lifecycle::Starting, None),
                Ok(false) => (Lifecycle::Disabled, None),
                Err(err) => (Lifecycle::Failed, Some(err.to_string())),
            },
            Some(Err(err)) => (Lifecycle::Failed, Some(err.clone())),
        };
        Self {
            config,
            state_dir,
            logging,
            identity_token,
            core_limit,
            child: Mutex::new(None),
            stopping: AtomicBool::new(false),
            restart_count: AtomicUsize::new(0),
            last_error: Mutex::new(error),
            marker: marker.map(StdMutex::new),
            stopping_child: Mutex::new(None),
            stopping_pid: AtomicU32::new(0),
            lifecycle: AtomicU8::new(lifecycle as u8),
            shutdown: Notify::new(),
        }
    }

    pub(super) async fn status(&self) -> ServiceStatus {
        let lifecycle = self.lifecycle.load(Ordering::SeqCst);
        if self.marker.is_some() || lifecycle == Lifecycle::Stopping as u8 {
            let running = lifecycle == Lifecycle::Running as u8;
            let pid = if running {
                self.child
                    .try_lock()
                    .ok()
                    .and_then(|child| child.as_ref().and_then(Child::id))
            } else {
                None
            };
            return ServiceStatus {
                name: self.config.name.clone(),
                required: self.config.required,
                state: Lifecycle::name(lifecycle).into(),
                pid,
                healthy: running && self.health_check().await.unwrap_or(false),
                restart_count: self.restart_count.load(Ordering::SeqCst),
                last_error: self.last_error.lock().await.clone(),
            };
        }
        let child_guard = self.child.lock().await;
        let (state, pid) = match child_guard.as_ref().and_then(|child| child.id()) {
            Some(pid) if process_exists(pid) => ("running".to_string(), Some(pid)),
            Some(_) => ("exited".to_string(), None),
            None => ("stopped".to_string(), None),
        };
        drop(child_guard);
        let healthy = self.health_check().await.unwrap_or(false);
        ServiceStatus {
            name: self.config.name.clone(),
            required: self.config.required,
            state,
            pid,
            healthy,
            restart_count: self.restart_count.load(Ordering::SeqCst),
            last_error: self.last_error.lock().await.clone(),
        }
    }

    pub(super) async fn health_check(&self) -> anyhow::Result<bool> {
        let lifecycle = self.lifecycle.load(Ordering::SeqCst);
        if lifecycle == Lifecycle::Stopping as u8
            || (self.marker.is_some() && lifecycle != Lifecycle::Running as u8)
        {
            return Ok(false);
        }
        let vars = self.vars();
        match &self.config.health_check {
            None | Some(HealthCheck::Process) => {
                let child = self.child.lock().await;
                Ok(child
                    .as_ref()
                    .and_then(|child| child.id())
                    .is_some_and(process_exists))
            }
            Some(HealthCheck::Tcp { host, port, .. }) => Ok(tokio::time::timeout(
                health_check_timeout(self.config.health_check.as_ref()),
                TcpStream::connect((host.as_str(), *port)),
            )
            .await
            .is_ok_and(|result| result.is_ok())),
            Some(HealthCheck::Http {
                url,
                expect_status,
                expect_json,
                ..
            }) => {
                let url = template::render(url, &vars)?;
                Ok(tokio::time::timeout(
                    health_check_timeout(self.config.health_check.as_ref()),
                    http_health(&url, expect_status.unwrap_or(200), expect_json),
                )
                .await
                .is_ok_and(|result| result.unwrap_or(false)))
            }
            Some(HealthCheck::Command { .. }) => Ok(false),
        }
    }

    fn vars(&self) -> Vars {
        BTreeMap::from([(
            "container_state_dir".to_string(),
            self.state_dir.display().to_string(),
        )])
    }

    pub(super) fn required_health_restart(&self) -> bool {
        self.config.required
            && !matches!(self.config.health_check, None | Some(HealthCheck::Process))
    }

    pub(super) async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.shutdown.notify_waiters();
        self.stop_active_child().await;
        self.set_lifecycle(Lifecycle::Stopped);
    }

    fn set_lifecycle(&self, lifecycle: Lifecycle) {
        self.lifecycle.store(lifecycle as u8, Ordering::SeqCst);
    }

    fn marker_present(&self) -> anyhow::Result<bool> {
        self.marker_present_with(resolve_user_marker)
    }

    fn marker_present_with(
        &self,
        resolve: impl FnOnce(&ServiceConfig) -> anyhow::Result<UserMarker>,
    ) -> anyhow::Result<bool> {
        let Some(marker) = &self.marker else {
            return Ok(true);
        };
        let mut marker = marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Successful account resolution is stable for this agent lifetime, but
        // failed NSS lookups must be retried on the next reconciliation.
        if marker.is_err() {
            *marker = resolve(&self.config).map_err(|error| error.to_string());
        }
        match marker.as_ref() {
            Ok(marker) => marker.present(),
            Err(error) => anyhow::bail!("{error}"),
        }
    }

    pub(super) async fn managed_pids(&self) -> [Option<u32>; 2] {
        // Inspect both while holding the active slot, so the handoff to the
        // stopping slot cannot create a gap in idle-reaper protection.
        let active = self.child.lock().await;
        let stopping = self.stopping_pid.load(Ordering::SeqCst);
        [
            active.as_ref().and_then(Child::id),
            (stopping != 0).then_some(stopping),
        ]
    }

    async fn stop_active_child(&self) {
        // Lock order is stopping -> active, also used by spawn. Keep the child
        // owned by the stopping slot through await, so cancellation cannot lose
        // it and concurrent shutdown waits for the same termination operation.
        let mut stopping = self.stopping_child.lock().await;
        if stopping.is_none() {
            let mut active = self.child.lock().await;
            if let Some(child) = active.as_ref() {
                self.stopping_pid
                    .store(child.id().unwrap_or(0), Ordering::SeqCst);
                self.set_lifecycle(Lifecycle::Stopping);
                *stopping = active.take();
            }
        }
        // Status, health, and idle inspection can now use the active slot
        // without waiting for shutdown_timeout.
        if let Some(child) = stopping.as_mut() {
            stop_child_gracefully(self, child).await;
            *stopping = None;
            self.stopping_pid.store(0, Ordering::SeqCst);
        }
    }
}

fn resolve_user_marker(config: &ServiceConfig) -> anyhow::Result<UserMarker> {
    let account = passwd_by_name(&config.user)?;
    UserMarker::new(account.home, account.uid, &config.name)
}

pub(super) async fn service_supervisor(
    service: Arc<ManagedService>,
    all_services: Vec<Arc<ManagedService>>,
    state: Arc<AgentState>,
) {
    if service.marker.is_some() {
        conditional_supervisor(service, all_services, state, Duration::from_secs(30)).await;
    } else {
        unconditional_supervisor(service, all_services, state).await;
    }
}

async fn conditional_supervisor(
    service: Arc<ManagedService>,
    all_services: Vec<Arc<ManagedService>>,
    state: Arc<AgentState>,
    poll_interval: Duration,
) {
    let mut previous_marker_error = None;
    loop {
        if service.stopping.load(Ordering::SeqCst) || state.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        match service.marker_present() {
            Ok(true) => {
                previous_marker_error = None;
                *service.last_error.lock().await = None;
                service.set_lifecycle(Lifecycle::Starting);
            }
            result => {
                let (lifecycle, error) = match result {
                    Ok(false) => (Lifecycle::Disabled, None),
                    Err(error) => (Lifecycle::Failed, Some(error.to_string())),
                    Ok(true) => unreachable!(),
                };
                log_marker_error(&service, &mut previous_marker_error, error.as_deref());
                service.set_lifecycle(lifecycle);
                *service.last_error.lock().await = error;
                let shutdown = service.shutdown.notified();
                tokio::pin!(shutdown);
                shutdown.as_mut().enable();
                if service.stopping.load(Ordering::SeqCst)
                    || state.shutting_down.load(Ordering::SeqCst)
                {
                    return;
                }
                tokio::select! {
                    _ = &mut shutdown => return,
                    _ = sleep(poll_interval) => continue,
                }
            }
        }

        // Keep this future alive across marker ticks so neither health cadence
        // nor dependency checks/backoff reset while enablement is unchanged.
        {
            let supervisor =
                unconditional_supervisor(service.clone(), all_services.clone(), state.clone());
            tokio::pin!(supervisor);
            let mut completed = false;
            let mut polls = tokio::time::interval_at(Instant::now() + poll_interval, poll_interval);
            polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let shutdown = service.shutdown.notified();
                tokio::pin!(shutdown);
                shutdown.as_mut().enable();
                if service.stopping.load(Ordering::SeqCst)
                    || state.shutting_down.load(Ordering::SeqCst)
                {
                    return;
                }
                tokio::select! {
                    biased;
                    _ = &mut shutdown => return,
                    _ = polls.tick() => {
                        let marker = service.marker_present();
                        let error = marker.as_ref().err().map(ToString::to_string);
                        log_marker_error(&service, &mut previous_marker_error, error.as_deref());
                        if !matches!(marker, Ok(true)) {
                            break;
                        }
                    }
                    result = &mut supervisor, if !completed => {
                        completed = true;
                        // A pre-spawn check can observe disablement before the
                        // next polling tick; reconcile that observation now.
                        if matches!(result, SupervisorExit::EnablementChanged) {
                            break;
                        }
                    }
                }
            }
        }
        // The supervisor future is dropped. Stopping is completed before a
        // reappearing marker can launch another process.
        service.stop_active_child().await;
    }
}

fn log_marker_error(service: &ManagedService, previous: &mut Option<String>, error: Option<&str>) {
    if previous.as_deref() != error {
        if let Some(error) = error {
            tracing::warn!(
                service = service.config.name,
                error,
                "service enablement inspection failed"
            );
        }
        *previous = error.map(str::to_owned);
    }
}

enum SupervisorExit {
    Finished,
    EnablementChanged,
}

async fn unconditional_supervisor(
    service: Arc<ManagedService>,
    all_services: Vec<Arc<ManagedService>>,
    state: Arc<AgentState>,
) -> SupervisorExit {
    let base_backoff = service
        .config
        .restart_backoff
        .as_deref()
        .and_then(|value| parse_duration(value).ok())
        .unwrap_or(Duration::from_secs(2));
    let max_backoff = service
        .config
        .restart_backoff_max
        .as_deref()
        .and_then(|value| parse_duration(value).ok())
        .unwrap_or(Duration::from_secs(30));
    let mut current_backoff = base_backoff;
    loop {
        if service.stopping.load(Ordering::SeqCst) {
            break;
        }
        if !matches!(service.marker_present(), Ok(true)) {
            return SupervisorExit::EnablementChanged;
        }
        service.set_lifecycle(Lifecycle::Starting);
        match wait_for_dependencies(&service, &all_services, state.access_flow_relay.as_deref())
            .await
        {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                *service.last_error.lock().await = Some(err.to_string());
                tracing::error!(service = service.config.name, error = %err, "service dependency configuration is invalid");
                sleep(current_backoff).await;
                current_backoff = std::cmp::min(current_backoff.saturating_mul(2), max_backoff);
                continue;
            }
        }
        let run_result = if let Err(err) =
            start_service_with_shutdown(&service, Some(&state.shutting_down)).await
        {
            *service.last_error.lock().await = Some(err.to_string());
            tracing::error!(service = service.config.name, error = %err, "service start failed");
            ServiceRunResult {
                exit_success: false,
                healthy_uptime: false,
            }
        } else {
            wait_for_service_exit_or_unhealthy(&service).await
        };
        service.set_lifecycle(Lifecycle::Exited);
        if !matches!(service.marker_present(), Ok(true)) {
            return SupervisorExit::EnablementChanged;
        }
        if run_result.healthy_uptime {
            current_backoff = base_backoff;
        }

        if service.stopping.load(Ordering::SeqCst)
            || !should_restart(service.config.restart, run_result.exit_success)
        {
            break;
        }

        let restart_count = service.restart_count.fetch_add(1, Ordering::SeqCst) + 1;
        tracing::warn!(
            service = service.config.name,
            restart_count,
            backoff_ms = current_backoff.as_millis(),
            exit_success = run_result.exit_success,
            "service restart scheduled"
        );
        sleep(current_backoff).await;
        current_backoff = std::cmp::min(current_backoff.saturating_mul(2), max_backoff);
    }
    SupervisorExit::Finished
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServiceRunResult {
    exit_success: bool,
    healthy_uptime: bool,
}

async fn wait_for_service_exit_or_unhealthy(service: &ManagedService) -> ServiceRunResult {
    let health_grace = service_startup_timeout(service);
    let started_at = Instant::now();
    let mut healthy_uptime = false;
    loop {
        sleep(health_check_interval(service.config.health_check.as_ref())).await;
        let exit_status = {
            let mut child_guard = service.child.lock().await;
            match child_guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        *child_guard = None;
                        Some(Ok(status.success()))
                    }
                    Ok(None) => None,
                    Err(err) => {
                        *child_guard = None;
                        Some(Err(err))
                    }
                },
                None => Some(Ok(true)),
            }
        };
        match exit_status {
            Some(Ok(success)) => {
                let healthy_uptime =
                    healthy_uptime || (success && started_at.elapsed() >= health_grace);
                if success {
                    *service.last_error.lock().await = None;
                    tracing::info!(
                        service = service.config.name,
                        "service process exited successfully"
                    );
                } else {
                    *service.last_error.lock().await = Some("service exited unsuccessfully".into());
                    tracing::warn!(
                        service = service.config.name,
                        "service process exited unsuccessfully"
                    );
                }
                return ServiceRunResult {
                    exit_success: success,
                    healthy_uptime,
                };
            }
            Some(Err(err)) => {
                *service.last_error.lock().await = Some(err.to_string());
                tracing::warn!(
                    service = service.config.name,
                    error = %err,
                    "failed to observe service exit status"
                );
                return ServiceRunResult {
                    exit_success: false,
                    healthy_uptime,
                };
            }
            None => {
                if started_at.elapsed() >= health_grace {
                    if service.required_health_restart() {
                        if service.health_check().await.unwrap_or(false) {
                            healthy_uptime = true;
                        } else {
                            *service.last_error.lock().await =
                                Some("required service health check failed".into());
                            tracing::warn!(
                                service = service.config.name,
                                startup_timeout_ms = health_grace.as_millis(),
                                "required service health check failed"
                            );
                            service.stop_active_child().await;
                            return ServiceRunResult {
                                exit_success: false,
                                healthy_uptime,
                            };
                        }
                    } else {
                        healthy_uptime = true;
                    }
                }
            }
        }
    }
}

fn service_startup_timeout(service: &ManagedService) -> Duration {
    service
        .config
        .startup_timeout
        .as_deref()
        .and_then(|value| parse_duration(value).ok())
        .unwrap_or(Duration::from_secs(10))
}

pub(super) fn should_restart(policy: RestartPolicy, exit_success: bool) -> bool {
    match policy {
        RestartPolicy::Never => false,
        RestartPolicy::OnFailure => !exit_success,
        RestartPolicy::Always => true,
    }
}

pub(super) async fn wait_for_dependencies(
    service: &ManagedService,
    all_services: &[Arc<ManagedService>],
    access_flow_relay: Option<&RelayControl>,
) -> anyhow::Result<bool> {
    if service.config.depends_on.is_empty() {
        return Ok(true);
    }
    // Dependency readiness gates process start. It is intentionally not bounded
    // by startup_timeout, which applies after this service has started.
    loop {
        if service.stopping.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let mut missing = Vec::new();
        for dep in &service.config.depends_on {
            if dep == crate::config::ACCESS_FLOW_RELAY_NODE {
                let Some(relay) = access_flow_relay else {
                    anyhow::bail!("dependency {dep:?} is not configured");
                };
                if !relay.is_ready() {
                    missing.push(dep.clone());
                }
                continue;
            }
            let Some(dep_service) = all_services
                .iter()
                .find(|candidate| candidate.config.name == *dep)
            else {
                anyhow::bail!("dependency {dep:?} is not configured");
            };
            if !dep_service.health_check().await.unwrap_or(false) {
                missing.push(dep.clone());
            }
        }
        if missing.is_empty() {
            let mut last_error = service.last_error.lock().await;
            if last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("waiting for dependencies: "))
            {
                *last_error = None;
            }
            return Ok(true);
        }
        *service.last_error.lock().await =
            Some(format!("waiting for dependencies: {}", missing.join(", ")));
        sleep(dependency_health_interval(&missing, all_services)).await;
    }
}

fn dependency_health_interval(
    missing: &[String],
    all_services: &[Arc<ManagedService>],
) -> Duration {
    missing
        .iter()
        .filter_map(|name| {
            all_services
                .iter()
                .find(|service| service.config.name == *name)
        })
        .map(|service| health_check_interval(service.config.health_check.as_ref()))
        .min()
        .unwrap_or(Duration::from_millis(250))
}

pub(super) fn health_check_interval(check: Option<&HealthCheck>) -> Duration {
    match check {
        Some(HealthCheck::Tcp {
            interval: Some(value),
            ..
        })
        | Some(HealthCheck::Http {
            interval: Some(value),
            ..
        }) => parse_duration(value).unwrap_or(Duration::from_secs(2)),
        _ => Duration::from_millis(250),
    }
}

pub(super) fn health_check_timeout(check: Option<&HealthCheck>) -> Duration {
    match check {
        Some(HealthCheck::Tcp {
            timeout: Some(value),
            ..
        })
        | Some(HealthCheck::Http {
            timeout: Some(value),
            ..
        }) => parse_duration(value).unwrap_or(Duration::from_secs(1)),
        _ => Duration::from_secs(1),
    }
}

#[cfg(test)]
async fn start_service(service: &ManagedService) -> anyhow::Result<()> {
    start_service_with_shutdown(service, None).await
}

async fn start_service_with_shutdown(
    service: &ManagedService,
    shutting_down: Option<&AtomicBool>,
) -> anyhow::Result<()> {
    let logs = service.state_dir.join("logs");
    tokio::fs::create_dir_all(&logs).await?;
    let log_path = logs.join(format!("{}.log", service.config.name));
    let service_log = Arc::new(Mutex::new(
        RotatingServiceLog::new(
            log_path.clone(),
            service.logging.max_bytes.unwrap_or(100 * 1024 * 1024),
            service.logging.max_files.unwrap_or(5),
        )
        .await?,
    ));
    let vars = service.vars();
    let command_argv = template::render_argv(&service.config.command, &vars)?;
    let identity = resolve_service_user(&service.config.user)?;
    let mut command = Command::from(child_command(&command_argv[0], service.core_limit));
    command.args(&command_argv[1..]);
    command.env_clear();
    command.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string()),
    );
    command.env("HOME", &identity.home);
    command.env("USER", &identity.name);
    command.env("LOGNAME", &identity.name);
    if let Some(cwd) = &service.config.cwd {
        command.current_dir(template::render(cwd, &vars)?);
    }
    for (key, value) in &service.config.env {
        if value.inherit.as_deref() == Some("AW_IDENTITY_TOKEN") {
            if key != "AW_IDENTITY_TOKEN" {
                anyhow::bail!(
                    "service deployment identity inheritance must use its canonical environment entry"
                );
            }
            let identity_token = service
                .identity_token
                .as_ref()
                .context("service deployment identity is unavailable")?;
            identity_token.expose(|bearer| {
                command.env(key, OsStr::from_bytes(bearer));
            });
        } else if let Some(value) = resolve_env(value, &vars)? {
            command.env(key, value);
        }
    }
    let stopping_slot = service.stopping_child.lock().await;
    anyhow::ensure!(
        stopping_slot.is_none(),
        "previous service child is still stopping"
    );
    let mut child_slot = service.child.lock().await;
    if service.config.user != "root" {
        let user = CString::new(service.config.user.clone())
            .with_context(|| format!("service user {:?} contains NUL", service.config.user))?;
        let groups =
            crate::unix_priv::resolve_user_groups(&user, identity.gid).with_context(|| {
                format!("resolve groups for service user {:?}", service.config.user)
            })?;
        unsafe {
            command.pre_exec(move || {
                crate::unix_priv::drop_to_user_pre_exec(identity.uid, identity.gid, &groups)
            });
        }
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    tracing::info!(
        service = service.config.name,
        user = service.config.user,
        log = %log_path.display(),
        "starting service"
    );
    anyhow::ensure!(service.marker_present()?, "service marker is absent");
    if service.stopping.load(Ordering::SeqCst)
        || shutting_down.is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
        anyhow::bail!("service {:?} is stopping", service.config.name);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn service {:?}", service.config.name))?;
    let pid = child.id();
    tracing::info!(service = service.config.name, pid, "service started");
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(copy_service_output(
            service.config.name.clone(),
            "stdout",
            stdout,
            service_log.clone(),
        ));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(copy_service_output(
            service.config.name.clone(),
            "stderr",
            stderr,
            service_log.clone(),
        ));
    }
    *child_slot = Some(child);
    service.set_lifecycle(Lifecycle::Running);
    Ok(())
}

async fn copy_service_output<R>(
    service: String,
    stream_name: &'static str,
    mut reader: R,
    log: Arc<Mutex<RotatingServiceLog>>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return,
            Ok(count) => {
                if let Err(err) = log.lock().await.write_all(&buffer[..count]).await {
                    tracing::warn!(
                        service,
                        stream = stream_name,
                        error = %err,
                        "failed to write service output"
                    );
                    return;
                }
            }
            Err(err) => {
                tracing::warn!(
                    service,
                    stream = stream_name,
                    error = %err,
                    "failed to read service output"
                );
                return;
            }
        }
    }
}

pub(super) struct RotatingServiceLog {
    rotation: RotationState,
    pub(super) file: tokio::fs::File,
}

impl RotatingServiceLog {
    pub(super) async fn new(
        path: PathBuf,
        max_bytes: u64,
        max_files: usize,
    ) -> anyhow::Result<Self> {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .with_context(|| format!("open {}", path.display()))?;
        let bytes_written = file.metadata().await?.len();
        Ok(Self {
            rotation: RotationState::new(path, max_bytes, max_files, bytes_written),
            file,
        })
    }

    pub(super) async fn write_all(&mut self, buffer: &[u8]) -> anyhow::Result<()> {
        self.rotate_if_needed(buffer.len()).await?;
        self.file.write_all(buffer).await?;
        self.rotation.record_write(buffer.len());
        Ok(())
    }

    async fn rotate_if_needed(&mut self, incoming: usize) -> anyhow::Result<()> {
        if !self.rotation.should_rotate(incoming) {
            return Ok(());
        }
        self.file.flush().await?;
        let plan = self.rotation.rotation_plan();
        for step in plan.steps() {
            match step {
                RotationStep::Remove { path } => {
                    let _ = tokio::fs::remove_file(path).await;
                }
                RotationStep::Rename { from, to } => {
                    rename_log_if_exists(from, to).await?;
                }
            }
        }
        // Reopen in append mode (not truncate) and reset accounting whether or
        // not the reopen succeeds, so a failed reopen cannot leave the writer on
        // the rotated-away inode with a stale byte counter that re-rotates on
        // every subsequent write.
        let opened = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(plan.active_path())
            .await
            .with_context(|| format!("open {}", plan.active_path().display()));
        self.rotation.reset_after_rotation();
        self.file = opened?;
        Ok(())
    }
}

// Rename `from` to `to`, treating a missing source as success. Avoids the
// try_exists()-then-rename TOCTOU and tolerates a generation file that another
// rotation already moved.
async fn rename_log_if_exists(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[derive(Debug)]
pub(super) struct ServiceUser {
    pub(super) uid: u32,
    pub(super) gid: u32,
    name: std::ffi::OsString,
    home: PathBuf,
}

pub(super) fn resolve_service_user(name: &str) -> anyhow::Result<ServiceUser> {
    let passwd = passwd_by_name(name)?;
    Ok(ServiceUser {
        uid: passwd.uid,
        gid: passwd.gid,
        name: passwd.name,
        home: passwd.home,
    })
}

fn resolve_env(value: &EnvValue, vars: &Vars) -> anyhow::Result<Option<String>> {
    value.resolve(vars)
}

async fn http_health(
    url: &str,
    expect_status: u16,
    expect_json: &BTreeMap<String, String>,
) -> anyhow::Result<bool> {
    let response = http_get(url).await?;
    if !response.status_matches(expect_status) {
        return Ok(false);
    }
    if expect_json.is_empty() {
        return Ok(true);
    }
    let Some(body) = response.body() else {
        return Ok(false);
    };
    Ok(matches!(
        check_json_fields(body, expect_json)?,
        JsonFieldCheck::Match
    ))
}

pub(super) fn service_stop_order(services: &[Arc<ManagedService>]) -> Vec<Arc<ManagedService>> {
    fn visit(
        name: &str,
        services: &[Arc<ManagedService>],
        visited: &mut BTreeSet<String>,
        ordered: &mut Vec<Arc<ManagedService>>,
    ) {
        if !visited.insert(name.to_string()) {
            return;
        }
        for dependent in services
            .iter()
            .filter(|candidate| candidate.config.depends_on.iter().any(|dep| dep == name))
        {
            visit(&dependent.config.name, services, visited, ordered);
        }
        if let Some(service) = services
            .iter()
            .find(|candidate| candidate.config.name == name)
        {
            ordered.push(service.clone());
        }
    }

    let mut visited = BTreeSet::new();
    let mut ordered = Vec::new();
    for service in services {
        visit(&service.config.name, services, &mut visited, &mut ordered);
    }
    ordered
}

pub(super) fn relay_dependent_service_stop_order(
    services: &[Arc<ManagedService>],
) -> Vec<Arc<ManagedService>> {
    let mut dependent_names: BTreeSet<String> = services
        .iter()
        .filter(|service| {
            service
                .config
                .depends_on
                .iter()
                .any(|dependency| dependency == crate::config::ACCESS_FLOW_RELAY_NODE)
        })
        .map(|service| service.config.name.clone())
        .collect();
    loop {
        let before = dependent_names.len();
        for service in services {
            if service
                .config
                .depends_on
                .iter()
                .any(|dependency| dependent_names.contains(dependency))
            {
                dependent_names.insert(service.config.name.clone());
            }
        }
        if dependent_names.len() == before {
            break;
        }
    }
    service_stop_order(services)
        .into_iter()
        .filter(|service| dependent_names.contains(&service.config.name))
        .collect()
}

async fn stop_child_gracefully(service: &ManagedService, child: &mut Child) {
    let timeout = service
        .config
        .shutdown_timeout
        .as_deref()
        .and_then(|value| parse_duration(value).ok())
        .unwrap_or(Duration::from_secs(10));
    if let Some(pid) = child.id() {
        tracing::info!(
            service = service.config.name,
            pid,
            timeout_ms = timeout.as_millis(),
            "sending SIGTERM to service"
        );
        let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(
                    service = service.config.name,
                    pid,
                    error = %err,
                    "failed to send SIGTERM to service"
                );
            }
        }
    }
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            tracing::info!(
                service = service.config.name,
                status = %status,
                "service stopped"
            );
        }
        Ok(Err(err)) => {
            tracing::warn!(
                service = service.config.name,
                error = %err,
                "failed while waiting for service shutdown"
            );
        }
        Err(_) => {
            tracing::warn!(
                service = service.config.name,
                timeout_ms = timeout.as_millis(),
                "service did not stop before timeout; sending SIGKILL"
            );
            let _ = child.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_user_preserves_current_accounts_identity_and_home() {
        let account = crate::unix_account::passwd_by_uid(unsafe { libc::geteuid() }).unwrap();
        let user = resolve_service_user(account.name.to_str().unwrap()).unwrap();
        assert_eq!(user.uid, account.uid);
        assert_eq!(user.gid, account.gid);
        assert_eq!(user.name, account.name);
        assert_eq!(user.home, account.home);
    }

    fn service_config(name: &str, command: Vec<String>) -> ServiceConfig {
        ServiceConfig {
            preserve_core_limit: None,
            name: name.to_string(),
            required: true,
            enablement: None,
            user: "root".to_string(),
            command,
            cwd: None,
            restart: RestartPolicy::Always,
            restart_backoff: None,
            restart_backoff_max: None,
            startup_timeout: Some("20ms".into()),
            shutdown_timeout: None,
            depends_on: Vec::new(),
            env: BTreeMap::new(),
            health_check: None,
        }
    }

    fn conditional_fixture(
        command: &str,
        restart: RestartPolicy,
    ) -> (
        tempfile::TempDir,
        Arc<ManagedService>,
        Arc<AgentState>,
        PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let marker = UserMarker::new(
            dir.path().to_path_buf(),
            unsafe { libc::getuid() },
            "worker",
        )
        .unwrap();
        let marker_path = marker.path().to_path_buf();
        std::fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
        let mut config = service_config(
            "worker",
            vec!["/bin/sh".into(), "-c".into(), command.into()],
        );
        config.required = false;
        config.enablement = Some(crate::config::ServiceEnablement::UserMarker {});
        config.restart = restart;
        config.cwd = Some(dir.path().display().to_string());
        config.shutdown_timeout = Some("2s".into());
        let service = Arc::new(ManagedService::with_marker(
            config,
            dir.path().to_path_buf(),
            LoggingConfig::default(),
            None,
            0,
            Some(Ok(marker)),
        ));
        let state = Arc::new(AgentState::new(
            dir.path().to_path_buf(),
            None,
            false,
            None,
            None,
            None,
        ));
        (dir, service, state, marker_path)
    }

    async fn await_state(service: &ManagedService, expected: Lifecycle) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while service.lifecycle.load(Ordering::SeqCst) != expected as u8 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn await_file(path: &std::path::Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stopping_unconditional_service_keeps_status_health_and_idle_inspection_responsive() {
        let (dir, mut service, state, _) = conditional_fixture(
            "trap 'printf stopping > stopping; while test ! -f release; do sleep 0.01; done; exit 0' TERM; printf ready > ready; while :; do sleep 0.01; done",
            RestartPolicy::Always,
        );
        let mutable = Arc::get_mut(&mut service).unwrap();
        mutable.marker = None;
        mutable.config.enablement = None;
        mutable.config.required = true;
        state.services.lock().await.push(service.clone());
        start_service(&service).await.unwrap();
        await_file(&dir.path().join("ready")).await;
        let pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        let stopping_service = service.clone();
        let stopping = tokio::spawn(async move { stopping_service.stop().await });
        await_file(&dir.path().join("stopping")).await;
        // The child's trap remains blocked until this test releases it. None of
        // these observations may wait for graceful termination to finish.
        let status = tokio::time::timeout(
            Duration::from_millis(250),
            super::super::status::status_payload(&state),
        )
        .await
        .expect("status waited for graceful stop");
        assert_eq!(status.services[0].state, "stopping");
        assert!(!status.services[0].healthy);
        assert!(!status.ready);
        assert!(
            !tokio::time::timeout(Duration::from_millis(250), service.health_check())
                .await
                .unwrap()
                .unwrap()
        );
        let pids = tokio::time::timeout(
            Duration::from_millis(250),
            super::super::idle::managed_service_pids(&state),
        )
        .await
        .expect("idle PID inspection waited for graceful stop");
        assert!(pids.contains(&pid));
        assert!(!stopping.is_finished());
        std::fs::write(dir.path().join("release"), "").unwrap();
        stopping.await.unwrap();
        assert!(
            !super::super::idle::managed_service_pids(&state)
                .await
                .contains(&pid)
        );
        assert!(!process_exists(pid));
    }

    #[tokio::test]
    async fn cancelled_stop_retains_child_for_rejoin_and_rejects_duplicate_spawn() {
        let (dir, service, state, marker) = conditional_fixture(
            "trap 'printf stopping > stopping; while test ! -f release; do sleep 0.01; done; exit 0' TERM; printf ready > ready; while :; do sleep 0.01; done",
            RestartPolicy::Always,
        );
        state.services.lock().await.push(service.clone());
        std::fs::write(&marker, "").unwrap();
        start_service(&service).await.unwrap();
        await_file(&dir.path().join("ready")).await;
        let pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        let stopping_service = service.clone();
        let first_stop = tokio::spawn(async move { stopping_service.stop_active_child().await });
        await_file(&dir.path().join("stopping")).await;
        first_stop.abort();
        assert!(first_stop.await.unwrap_err().is_cancelled());
        assert!(service.child.lock().await.is_none());
        assert_eq!(
            service.stopping_child.lock().await.as_ref().unwrap().id(),
            Some(pid)
        );
        assert!(
            start_service(&service)
                .await
                .unwrap_err()
                .to_string()
                .contains("still stopping")
        );
        assert!(
            super::super::idle::managed_service_pids(&state)
                .await
                .contains(&pid)
        );
        assert!(process_exists(pid));
        let stopping_service = service.clone();
        let second_stop = tokio::spawn(async move { stopping_service.stop().await });
        tokio::task::yield_now().await;
        assert!(!second_stop.is_finished());
        std::fs::write(dir.path().join("release"), "").unwrap();
        second_stop.await.unwrap();
        assert!(service.stopping_child.lock().await.is_none());
        assert!(!process_exists(pid));
        assert!(
            !super::super::idle::managed_service_pids(&state)
                .await
                .contains(&pid)
        );
    }

    #[test]
    fn failed_marker_account_lookup_is_retried_until_resolution_succeeds() {
        let (dir, service, _, marker_path) = conditional_fixture("exit 0", RestartPolicy::Never);
        let marker = service
            .marker
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        let recovering = ManagedService::with_marker(
            service.config.clone(),
            dir.path().to_path_buf(),
            LoggingConfig::default(),
            None,
            0,
            Some(Err("initial NSS lookup failed".into())),
        );
        assert_eq!(
            recovering.lifecycle.load(Ordering::SeqCst),
            Lifecycle::Failed as u8
        );
        assert!(
            recovering
                .marker_present_with(|_| anyhow::bail!("NSS is still unavailable"))
                .unwrap_err()
                .to_string()
                .contains("still unavailable")
        );
        std::fs::write(&marker_path, "").unwrap();
        assert!(
            recovering
                .marker_present_with(|config| {
                    assert_eq!(config.name, "worker");
                    Ok(marker)
                })
                .unwrap()
        );
        assert!(
            recovering
                .marker_present_with(|_| panic!("successful resolution should be cached"))
                .unwrap()
        );
        std::fs::remove_file(&marker_path).unwrap();
        assert!(
            !recovering
                .marker_present_with(|_| panic!("successful resolution should be cached"))
                .unwrap()
        );
    }

    #[tokio::test]
    async fn marker_toggles_graceful_process_and_optional_readiness() {
        let (dir, service, state, marker) = conditional_fixture(
            "trap 'printf stopped > stopped; exit 0' TERM; printf ready > ready; while :; do sleep 0.02; done",
            RestartPolicy::Always,
        );
        state.services.lock().await.push(service.clone());
        assert_eq!(service.status().await.state, "disabled");
        assert!(!service.health_check().await.unwrap());
        assert!(super::super::status::status_payload(&state).await.ready);
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        tokio::task::yield_now().await;
        assert!(service.child.lock().await.is_none());
        std::fs::write(&marker, "ignored marker contents").unwrap();
        await_file(&dir.path().join("ready")).await;
        await_state(&service, Lifecycle::Running).await;
        let first_pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        std::fs::remove_file(&marker).unwrap();
        await_state(&service, Lifecycle::Disabled).await;
        assert!(dir.path().join("stopped").exists());
        assert!(!process_exists(first_pid));
        assert_eq!(service.restart_count.load(Ordering::SeqCst), 0);
        std::fs::remove_file(dir.path().join("ready")).unwrap();
        std::fs::write(&marker, "").unwrap();
        await_file(&dir.path().join("ready")).await;
        await_state(&service, Lifecycle::Running).await;
        service.stop().await;
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(service.child.lock().await.is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn marker_reenable_keeps_the_service_core_limit() {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limits) },
            0
        );
        let hard = limits.rlim_max.min(1 << 20);
        let (dir, mut service, state, marker) = conditional_fixture(
            "grep '^Max core file size' /proc/self/limits >> limits",
            RestartPolicy::Never,
        );
        Arc::get_mut(&mut service).unwrap().core_limit = hard;
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        for _ in 0..2 {
            std::fs::write(&marker, "").unwrap();
            await_state(&service, Lifecycle::Exited).await;
            std::fs::remove_file(&marker).unwrap();
            await_state(&service, Lifecycle::Disabled).await;
        }
        service.stop().await;
        worker.await.unwrap();
        let output = std::fs::read_to_string(dir.path().join("limits")).unwrap();
        assert_eq!(output.lines().count(), 2);
        for row in output.lines() {
            let fields: Vec<_> = row.split_whitespace().collect();
            assert_eq!(fields[4], "0");
            assert_eq!(fields[5], hard.to_string());
        }
    }

    #[tokio::test]
    async fn marker_terminal_restart_policies_wait_for_observed_disable_then_enable() {
        for (policy, command) in [
            (RestartPolicy::Never, "exit 17"),
            (RestartPolicy::OnFailure, "exit 0"),
        ] {
            let (dir, service, state, marker) =
                conditional_fixture(&format!("printf 'run\\n' >> starts; {command}"), policy);
            std::fs::write(&marker, "").unwrap();
            let worker = tokio::spawn(conditional_supervisor(
                service.clone(),
                vec![],
                state,
                Duration::from_millis(10),
            ));
            await_state(&service, Lifecycle::Exited).await;
            sleep(Duration::from_millis(40)).await;
            assert_eq!(
                std::fs::read_to_string(dir.path().join("starts"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
            assert_eq!(service.restart_count.load(Ordering::SeqCst), 0);
            std::fs::remove_file(&marker).unwrap();
            await_state(&service, Lifecycle::Disabled).await;
            std::fs::write(&marker, "").unwrap();
            await_state(&service, Lifecycle::Running).await;
            await_state(&service, Lifecycle::Exited).await;
            assert_eq!(
                std::fs::read_to_string(dir.path().join("starts"))
                    .unwrap()
                    .lines()
                    .count(),
                2
            );
            service.stop().await;
            worker.await.unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_joins_marker_stop_and_recreation_does_not_overlap_children() {
        let (dir, service, state, marker) = conditional_fixture(
            "trap 'printf stopping > stopping; while test ! -f release; do sleep 0.01; done; printf stopped > stopped; exit 0' TERM; printf ready > ready; while :; do sleep 0.01; done",
            RestartPolicy::Always,
        );
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        await_file(&dir.path().join("ready")).await;
        let pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        std::fs::remove_file(&marker).unwrap();
        await_file(&dir.path().join("stopping")).await;
        assert_eq!(service.status().await.state, "stopping");
        std::fs::write(&marker, "").unwrap();
        let stopping_service = service.clone();
        let shutdown = tokio::spawn(async move { stopping_service.stop().await });
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        assert!(process_exists(pid));
        std::fs::write(dir.path().join("release"), "").unwrap();
        shutdown.await.unwrap();
        worker.await.unwrap();
        assert!(dir.path().join("stopped").exists());
        assert!(!process_exists(pid));
        assert!(service.child.lock().await.is_none());
    }

    #[tokio::test]
    async fn marker_recreated_during_stop_waits_for_old_child_before_starting_again() {
        let (dir, service, state, marker) = conditional_fixture(
            "trap 'printf stopping > stopping; while test ! -f release; do sleep 0.01; done; exit 0' TERM; printf ready > ready; while :; do sleep 0.01; done",
            RestartPolicy::Always,
        );
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        await_file(&dir.path().join("ready")).await;
        let old_pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        std::fs::remove_file(dir.path().join("ready")).unwrap();
        std::fs::remove_file(&marker).unwrap();
        await_file(&dir.path().join("stopping")).await;
        std::fs::write(&marker, "").unwrap();
        assert_eq!(service.status().await.state, "stopping");
        assert!(process_exists(old_pid));
        assert!(!dir.path().join("ready").exists());
        std::fs::write(dir.path().join("release"), "").unwrap();
        await_file(&dir.path().join("ready")).await;
        await_state(&service, Lifecycle::Running).await;
        assert!(!process_exists(old_pid));
        assert_ne!(
            service.child.lock().await.as_ref().unwrap().id(),
            Some(old_pid)
        );
        service.stop().await;
        worker.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn marker_removal_interrupts_long_dependency_wait_without_stopping_dependency() {
        let (dir, mut service, state, marker) =
            conditional_fixture("touch started", RestartPolicy::Always);
        Arc::get_mut(&mut service).unwrap().config.depends_on = vec!["dependency".into()];
        let mut dependency_config = service_config("dependency", vec!["/bin/true".into()]);
        dependency_config.health_check = Some(HealthCheck::Tcp {
            host: "127.0.0.1".into(),
            port: 0,
            interval: Some("10m".into()),
            timeout: Some("1ms".into()),
        });
        let dependency = Arc::new(ManagedService::new(
            dependency_config,
            dir.path().to_path_buf(),
            LoggingConfig::default(),
        ));
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![dependency.clone()],
            state,
            Duration::from_secs(30),
        ));
        tokio::task::yield_now().await;
        std::fs::remove_file(&marker).unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(service.status().await.state, "disabled");
        assert!(!dir.path().join("started").exists());
        assert!(!dependency.stopping.load(Ordering::SeqCst));
        service.stop().await;
        worker.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn marker_removal_cancels_restart_backoff_and_reenable_resets_it() {
        let (_dir, mut service, state, marker) = conditional_fixture("", RestartPolicy::Always);
        let config = &mut Arc::get_mut(&mut service).unwrap().config;
        config.command = vec!["/no/such/service-program".into()];
        config.restart_backoff = Some("10m".into());
        config.restart_backoff_max = Some("20m".into());
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_secs(30),
        ));
        // Async filesystem work uses the blocking pool; allow it to finish before
        // advancing the clock rather than relying on filesystem timing.
        let wall_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while service.restart_count.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < wall_deadline,
                "initial spawn attempt did not complete"
            );
            tokio::task::yield_now().await;
        }
        std::fs::remove_file(&marker).unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(service.status().await.state, "disabled");
        tokio::time::advance(Duration::from_secs(1200)).await;
        tokio::task::yield_now().await;
        assert_eq!(service.restart_count.load(Ordering::SeqCst), 1);
        std::fs::write(&marker, "").unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        let wall_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while service.restart_count.load(Ordering::SeqCst) == 1 {
            assert!(
                std::time::Instant::now() < wall_deadline,
                "reenabled spawn attempt did not complete"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(service.restart_count.load(Ordering::SeqCst), 2);
        service.stop().await;
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn enabled_failure_restarts_and_long_health_interval_does_not_delay_disable() {
        let (dir, mut service, state, marker) = conditional_fixture(
            "printf 'run\\n' >> starts; exit 17",
            RestartPolicy::OnFailure,
        );
        Arc::get_mut(&mut service).unwrap().config.restart_backoff = Some("1ms".into());
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::fs::read_to_string(dir.path().join("starts"))
                .unwrap_or_default()
                .lines()
                .count()
                < 2
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(service.restart_count.load(Ordering::SeqCst) >= 1);
        std::fs::remove_file(&marker).unwrap();
        await_state(&service, Lifecycle::Disabled).await;
        service.stop().await;
        worker.await.unwrap();

        let (dir, mut service, state, marker) = conditional_fixture(
            "trap '' TERM; printf ready > ready; exec sleep 60",
            RestartPolicy::Always,
        );
        let config = &mut Arc::get_mut(&mut service).unwrap().config;
        config.shutdown_timeout = Some("30ms".into());
        config.health_check = Some(HealthCheck::Tcp {
            host: "127.0.0.1".into(),
            port: 0,
            interval: Some("10m".into()),
            timeout: None,
        });
        std::fs::write(&marker, "").unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        await_file(&dir.path().join("ready")).await;
        let pid = service.child.lock().await.as_ref().unwrap().id().unwrap();
        std::fs::remove_file(&marker).unwrap();
        await_state(&service, Lifecycle::Disabled).await;
        assert!(!process_exists(pid));
        assert_eq!(service.restart_count.load(Ordering::SeqCst), 0);
        service.stop().await;
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn agent_shutdown_blocks_enablement_before_ordered_service_stop() {
        let (dir, service, state, marker) =
            conditional_fixture("touch started", RestartPolicy::Always);
        std::fs::write(&marker, "").unwrap();
        state.shutting_down.store(true, Ordering::SeqCst);
        assert!(
            start_service_with_shutdown(&service, Some(&state.shutting_down))
                .await
                .is_err()
        );
        conditional_supervisor(service.clone(), vec![], state, Duration::from_millis(10)).await;
        assert!(!dir.path().join("started").exists());
        assert!(service.child.lock().await.is_none());
        service.stop().await;
    }

    #[tokio::test]
    async fn invalid_marker_is_failed_and_does_not_enable_external_health_endpoint() {
        let (_dir, mut service, state, marker) =
            conditional_fixture("exit 0", RestartPolicy::Always);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        Arc::get_mut(&mut service).unwrap().config.health_check = Some(HealthCheck::Tcp {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            interval: None,
            timeout: None,
        });
        std::os::unix::fs::symlink("missing", &marker).unwrap();
        let worker = tokio::spawn(conditional_supervisor(
            service.clone(),
            vec![],
            state,
            Duration::from_millis(10),
        ));
        await_state(&service, Lifecycle::Failed).await;
        let status = service.status().await;
        assert_eq!(status.state, "failed");
        assert!(status.last_error.is_some());
        assert!(!status.healthy);
        service.stop().await;
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn service_run_result_does_not_reset_backoff_for_immediate_crash() {
        let dir = tempfile::tempdir().unwrap();
        let service = ManagedService::new(
            service_config(
                "crash",
                vec!["/bin/sh".into(), "-c".into(), "exit 17".into()],
            ),
            dir.path().to_path_buf(),
            LoggingConfig::default(),
        );

        start_service(&service).await.unwrap();
        // Synchronize on exit instead of assuming the OS schedules this shell
        // before the first health poll under a concurrent full-suite run. Keep
        // the child in its slot: try_wait will observe Tokio's cached status.
        let mut child = service.child.lock().await;
        let status = tokio::time::timeout(Duration::from_secs(5), child.as_mut().unwrap().wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(17));
        drop(child);
        let result = wait_for_service_exit_or_unhealthy(&service).await;

        assert_eq!(
            result,
            ServiceRunResult {
                exit_success: false,
                healthy_uptime: false,
            }
        );
    }

    #[tokio::test]
    async fn service_run_result_resets_backoff_after_startup_grace() {
        let dir = tempfile::tempdir().unwrap();
        let service = ManagedService::new(
            service_config(
                "stable",
                vec!["/bin/sh".into(), "-c".into(), "sleep 0.1".into()],
            ),
            dir.path().to_path_buf(),
            LoggingConfig::default(),
        );

        start_service(&service).await.unwrap();
        let result = wait_for_service_exit_or_unhealthy(&service).await;

        assert_eq!(
            result,
            ServiceRunResult {
                exit_success: true,
                healthy_uptime: true,
            }
        );
    }

    #[test]
    fn managed_service_debug_omits_canonical_and_invalid_identity_environment_sources() {
        for (destination, source) in [
            ("AW_IDENTITY_TOKEN", "AW_IDENTITY_TOKEN"),
            ("AW_IDENTITY_TOKEN", "private-token.locator"),
            ("private-token.destination", "AW_IDENTITY_TOKEN"),
        ] {
            let mut config = service_config("debug-redaction", vec!["/bin/true".into()]);
            config.env.insert(
                destination.into(),
                EnvValue {
                    value: None,
                    file: None,
                    inherit: Some(source.into()),
                    interpolate: true,
                    required: true,
                },
            );
            let service = ManagedService::new(
                config,
                PathBuf::from("/tmp/managed-service-debug"),
                LoggingConfig::default(),
            );

            let debug = format!("{service:?}");
            assert!(debug.contains("env_entry_count: 1"), "{debug}");
            assert!(!debug.contains(destination), "{debug}");
            assert!(!debug.contains(source), "{debug}");
        }
    }

    #[tokio::test]
    async fn approved_service_reuses_retained_identity_across_restarts_without_debug_exposure() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("identity-values");
        let bearer_value = b"abcdefghijklmnopqrstuvwxyzABCDEF";
        let mut config = service_config(
            "approved",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "printf '%s\\n' \"$AW_IDENTITY_TOKEN\" >> '{}'",
                    output.display()
                ),
            ],
        );
        config.env.insert(
            "AW_IDENTITY_TOKEN".into(),
            EnvValue {
                value: None,
                file: None,
                inherit: Some("AW_IDENTITY_TOKEN".into()),
                interpolate: true,
                required: true,
            },
        );
        let bearer = Arc::new(SensitiveBearer::new(bearer_value).unwrap());
        let service = ManagedService::configured(
            config,
            dir.path().to_path_buf(),
            LoggingConfig::default(),
            Some(bearer),
            0,
        );

        let debug = format!("{service:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains(std::str::from_utf8(bearer_value).unwrap()));

        for _ in 0..2 {
            start_service(&service).await.unwrap();
            let mut child = service.child.lock().await.take().unwrap();
            assert!(child.wait().await.unwrap().success());
        }

        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "abcdefghijklmnopqrstuvwxyzABCDEF\nabcdefghijklmnopqrstuvwxyzABCDEF\n"
        );
    }
}
