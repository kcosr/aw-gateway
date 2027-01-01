//! One host may claim an exclusive, ephemeral container. Profiles are loaded
//! once from the authenticated owner, never from the writable workspace.
use super::{
    AgentState, ControlRequest, ControlRequestId, ControlSuccess, ForcedExitStatus,
    exit_pid1_agent_process_for_state, schedule_forced_exit_after, write_control_response_ref,
};
use crate::agent::state::SocketOwner;
use crate::agent_control::{OwnerParams, StreamProfile};
use anyhow::{Context, ensure};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
use tokio::time::{Duration, sleep};

#[path = "stream.rs"]
mod stream;

struct Enrollment {
    instance: String,
    profiles: BTreeMap<String, StreamProfile>,
    terminals: Semaphore,
    pty_slots: usize,
}

pub(super) struct Owner {
    who: SocketOwner,
    enrollment: OnceLock<Enrollment>,
    pipes: Semaphore,
    children: Children,
}

impl Owner {
    pub(super) fn external_peer(stream: &UnixStream) -> bool {
        matches!(stream.peer_cred(), Ok(c) if c.pid() == Some(0))
    }

    pub(super) fn start(state: &Arc<AgentState>) -> anyhow::Result<Arc<Self>> {
        let who = state.socket_owner.context("no stream account")?;
        ensure!(
            std::process::id() == 1 && unsafe { libc::geteuid() } == 0,
            "owner mode requires a root agent in a private PID namespace"
        );
        ensure!(
            who.uid != 0
                && who.gid != 0
                && state.control_token.as_ref().is_some_and(|s| !s.is_empty()),
            "owner mode requires a non-root session account and control token"
        );
        ensure!(
            !state.bridge_enabled && state.idle_cleanup.is_none(),
            "owner mode requires exclusive access and host cleanup"
        );
        let owner = Arc::new(Self::new(who));
        let state = state.clone();
        let running = owner.clone();
        tokio::spawn(async move {
            // The host can disappear between container creation and enrollment.
            sleep(Duration::from_secs(120)).await;
            if running.enrollment.get().is_none() {
                exit_pid1_agent_process_for_state(&state, ForcedExitStatus::Fatal);
            }
        });
        Ok(owner)
    }

    fn new(who: SocketOwner) -> Self {
        Self {
            who,
            enrollment: OnceLock::new(),
            pipes: Semaphore::new(1),
            children: Children::default(),
        }
    }

    fn enroll(&self, params: OwnerParams) -> anyhow::Result<&Enrollment> {
        ensure!(!params.profiles.is_empty());
        for (name, profile) in &params.profiles {
            crate::config::validate_name("profile", name)?;
            profile.validate()?;
        }
        ensure!(
            params.pty_slots <= crate::agent_control::MAX_OWNER_PTY_SLOTS,
            "invalid owner PTY limit"
        );
        let pty_slots = usize::from(params.pty_slots);
        let value = Enrollment {
            terminals: Semaphore::new(pty_slots),
            pty_slots,
            instance: crate::random::random_hex(16)?,
            profiles: params.profiles,
        };
        ensure!(self.enrollment.set(value).is_ok(), "owner already claimed");
        Ok(self.enrollment.get().expect("enrolled"))
    }

    pub(super) async fn serve(
        &self,
        mut socket: UnixStream,
        id: ControlRequestId,
        request: ControlRequest,
        state: &Arc<AgentState>,
    ) -> anyhow::Result<()> {
        match request {
            ControlRequest::Own(params) => {
                ensure!(
                    state.services.lock().await.is_empty(),
                    "owned streams cannot share the container with managed services"
                );
                let mut exits =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
                let enrolled = self.enroll(params)?;
                let response = ControlSuccess::new(id, json!({"instance":enrolled.instance}));
                let released = async {
                    write_control_response_ref(&mut socket, response).await?;
                    loop {
                        tokio::select! {
                            byte = socket.read_u8() => return Ok::<_, anyhow::Error>(byte? == 1),
                            Some(()) = exits.recv() => self.children.reap_orphans(),
                        }
                    }
                }
                .await;
                self.pipes.close();
                enrolled.terminals.close();
                // Explicit handback permits only ordinary teardown. EOF or a
                // dirty handback must stop even children that called setsid().
                if !matches!(released, Ok(true))
                    || self.pipes.available_permits() != 1
                    || enrolled.terminals.available_permits() != enrolled.pty_slots
                {
                    exit_pid1_agent_process_for_state(state, ForcedExitStatus::Fatal);
                }
                // Even if the host dies between handback and ordinary teardown,
                // an exclusive guest must never outlive its owner indefinitely.
                schedule_forced_exit_after(
                    state.clone(),
                    Duration::from_secs(5),
                    "owner-release",
                    ForcedExitStatus::Success,
                );
                // Acknowledge only after closing admission and accounting for every child.
                socket.write_all(&[1]).await?;
                Ok(())
            }
            ControlRequest::OpenStream(params) => {
                let enrolled = self.enrollment.get().context("no owner")?;
                ensure!(params.instance == enrolled.instance, "stale owner");
                let profile = enrolled
                    .profiles
                    .get(&params.profile)
                    .context("unknown profile")?;
                profile.validate_request(&params)?;
                let slots = if profile.pty {
                    &enrolled.terminals
                } else {
                    &self.pipes
                };
                let mut slot = match slots.try_acquire() {
                    Ok(permit) => Some(permit),
                    Err(tokio::sync::TryAcquireError::NoPermits) if profile.pty => {
                        return stream::refuse(socket, id, &params.instance).await;
                    }
                    Err(error) => return Err(error.into()),
                };
                let result = stream::serve(
                    socket,
                    id,
                    self.who,
                    &self.children,
                    profile,
                    params,
                    &mut slot,
                )
                .await;
                if profile.required && result.is_err() {
                    // Uncertain worker outcome invalidates the whole boot,
                    // including its detached commands and unrelated terminals.
                    exit_pid1_agent_process_for_state(state, ForcedExitStatus::Fatal);
                }
                result
            }
            _ => unreachable!("ordinary control methods handled by control socket"),
        }
    }
}

/// PID 1 inherits orphaned grandchildren. Exclude direct children until Tokio
/// has reported their real status. Serializing spawn with this scan closes the
/// race between a short-lived child exiting and registration of its PID.
#[derive(Default)]
struct Children(Mutex<BTreeSet<i32>>);

struct ChildRegistration<'a> {
    pid: i32,
    children: &'a Children,
}

impl Drop for ChildRegistration<'_> {
    fn drop(&mut self) {
        self.children.0.lock().unwrap().remove(&self.pid);
    }
}

impl Children {
    fn spawn(&self, mut command: Command) -> anyhow::Result<(Child, ChildRegistration<'_>)> {
        let mut direct = self.0.lock().unwrap();
        let child = command.spawn()?;
        let pid = child.id().context("missing child PID")? as i32;
        direct.insert(pid);
        Ok((
            child,
            ChildRegistration {
                pid,
                children: self,
            },
        ))
    }

    fn reap_orphans(&self) {
        let direct = self.0.lock().unwrap();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            if pid > 1 && !direct.contains(&pid) {
                // WNOHANG on a specific positive PID reaps only our own
                // already-exited children. Other processes return ECHILD.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::StreamParams;
    use tokio::io::AsyncWriteExt;

    fn profiles() -> OwnerParams {
        serde_json::from_value(
            json!({"token":"TEST_ONLY","pty_slots":7,"profiles":{"worker":{
                "argv":["/bin/cat"],"cwd":"/work","pty":false,"required":true
            }}}),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn same_namespace_peer_cannot_control_an_owned_guest() {
        let (client, server) = UnixStream::pair().unwrap();
        assert!(!Owner::external_peer(&server));
        let token = profiles().token;
        let state = Arc::new(AgentState::new(
            "/tmp".into(),
            None,
            false,
            Some(token),
            None,
            None,
        ));
        let control = super::super::handle_control_connection(
            state,
            server,
            Arc::new(Semaphore::new(1)),
            None,
        );
        let ordinary = async {
            let mut client = client;
            let request = super::super::ControlEnvelope {
                id: json!(3),
                request: ControlRequest::Own(profiles()),
            };
            client
                .write_all(&serde_json::to_vec(&request).unwrap())
                .await
                .unwrap();
            client.write_u8(b'\n').await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            let value: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(value["error"]["code"], "unsupported");
        };
        let (result, ()) = tokio::join!(control, ordinary);
        result.unwrap();
    }

    #[tokio::test]
    async fn owner_loss_or_dirty_handback_exits_the_agent() {
        // Run the PID 1 exit path only inside an isolated test binary.
        const CHILD: &str = "AW_GATEWAY_OWNER_EXIT_TEST";
        let Ok(case) = std::env::var(CHILD) else {
            for case in ["eof", "worker", "terminal"] {
                let result = crate::process_security::child_command(
                    std::env::current_exe().unwrap().to_str().unwrap(),
                    0,
                )
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, case)
                .output()
                .unwrap();
                assert_eq!(result.status.code(), Some(1), "{case}: {result:?}");
            }
            return;
        };
        let state = Arc::new(AgentState::new(
            "/tmp".into(),
            None,
            false,
            None,
            None,
            None,
        ));
        let owner = Owner::new(SocketOwner {
            uid: 1000,
            gid: 1000,
        });
        let (mut client, server) = UnixStream::pair().unwrap();
        let serving = owner.serve(server, json!(1), ControlRequest::Own(profiles()), &state);
        let owner = &owner;
        let lost = async move {
            while client.read_u8().await.unwrap() != b'\n' {}
            let _active = match case.as_str() {
                "worker" => Some(owner.pipes.try_acquire().unwrap()),
                "terminal" => Some(
                    owner
                        .enrollment
                        .get()
                        .unwrap()
                        .terminals
                        .try_acquire()
                        .unwrap(),
                ),
                "eof" => None,
                _ => panic!("unknown test case"),
            };
            if case != "eof" {
                client.write_u8(1).await.unwrap();
                assert!(client.read_u8().await.is_err(), "unexpected clean handback");
            }
        };
        let _ = tokio::join!(serving, lost);
        panic!("agent survived owner loss or dirty handback");
    }

    #[test]
    fn agent_checks_terminal_capacity_before_claiming_the_guest() {
        let owner = Owner::new(SocketOwner {
            uid: 1000,
            gid: 1000,
        });
        let mut params = profiles();
        params.pty_slots = crate::agent_control::MAX_OWNER_PTY_SLOTS + 1;
        assert!(owner.enroll(params.clone()).is_err());
        params.pty_slots = 0;
        let enrolled = owner.enroll(params).unwrap();
        assert!(enrolled.terminals.try_acquire().is_err());
        assert!(owner.pipes.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn enrollment_is_exclusive_and_reserves_pipe_capacity() {
        if !crate::isolated_descriptor_test() {
            return;
        }
        let owner = Owner::new(SocketOwner {
            uid: 1000,
            gid: 1000,
        });
        let state = Arc::new(AgentState::new(
            "/tmp".into(),
            None,
            false,
            None,
            None,
            None,
        ));
        let (mut host, peer) = UnixStream::pair().unwrap();
        let request = ControlRequest::Own(profiles());
        let serving = owner.serve(peer, json!(1), request, &state);
        let control = async {
            let mut response = vec![];
            loop {
                let byte = host.read_u8().await.unwrap();
                if byte == b'\n' {
                    break;
                }
                response.push(byte);
            }
            let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
            let pin = value["result"]["instance"].as_str().unwrap();
            assert_eq!(pin.len(), 32);
            assert_eq!(pin, owner.enrollment.get().unwrap().instance);
            let terminals = &owner.enrollment.get().unwrap().terminals;
            let mut active = vec![];
            for _ in 0..7 {
                active.push(terminals.try_acquire().unwrap());
            }
            assert!(terminals.try_acquire().is_err());
            let worker = owner.pipes.try_acquire().unwrap();
            assert!(owner.pipes.try_acquire().is_err());
            drop(worker);
            drop(active);
            assert!(owner.enroll(profiles()).is_err());
            let wrong = StreamParams {
                token: "TEST_ONLY".into(),
                instance: "stale".into(),
                profile: "worker".into(),
                size: None,
                env: BTreeMap::new(),
                cwd: None,
            };
            let (_controller, peer) = UnixStream::pair().unwrap();
            assert!(
                owner
                    .serve(peer, json!(2), ControlRequest::OpenStream(wrong), &state)
                    .await
                    .is_err()
            );
            host.write_u8(1).await.unwrap();
            assert_eq!(host.read_u8().await.unwrap(), 1);
        };
        let (result, ()) = tokio::join!(serving, control);
        result.unwrap();
        assert!(owner.pipes.try_acquire().is_err());
        assert!(
            owner
                .enrollment
                .get()
                .unwrap()
                .terminals
                .try_acquire()
                .is_err()
        );
        assert!(owner.enroll(profiles()).is_err());
    }

    #[tokio::test]
    async fn prelaunch_refusals_for_missing_cwd_and_full_terminal_capacity_keep_worker_alive() {
        if !crate::isolated_descriptor_test() {
            return;
        }
        let owner = Owner::new(SocketOwner {
            uid: 1000,
            gid: 1000,
        });
        let state = Arc::new(AgentState::new(
            "/tmp".into(),
            None,
            false,
            None,
            None,
            None,
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut params = profiles();
        params.profiles.insert(
            "shell".into(),
            serde_json::from_value(json!({
                "argv":["/bin/bash"],"cwd":dir.path(),"pty":true,"required":false
            }))
            .unwrap(),
        );
        let enrolled = owner.enroll(params).unwrap();
        let instance = &enrolled.instance;
        let _worker = owner.pipes.try_acquire().unwrap();
        for count in [0, enrolled.pty_slots] {
            let _held: Vec<_> = (0..count)
                .map(|_| enrolled.terminals.try_acquire().unwrap())
                .collect();
            let (mut client, server) = UnixStream::pair().unwrap();
            let request = ControlRequest::OpenStream(StreamParams {
                token: "TEST_ONLY".into(),
                instance: instance.clone(),
                profile: "shell".into(),
                size: Some([80, 24]),
                env: BTreeMap::new(),
                cwd: Some(dir.path().join("missing").display().to_string()),
            });
            owner
                .serve(server, json!("process"), request, &state)
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&response).unwrap(),
                json!({"id":"process","ok":true,"result":{"instance":instance,"refused":true}})
            );
            assert_eq!(
                enrolled.terminals.available_permits(),
                enrolled.pty_slots - count
            );
            assert_eq!(owner.pipes.available_permits(), 0);
            assert!(owner.children.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn orphan_collection_cannot_steal_direct_exit_status() {
        if !crate::isolated_descriptor_test() {
            return;
        }
        let children = Children::default();
        let mut exits =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).unwrap();
        let (mut direct, _registration) = children
            .spawn(Command::from(crate::process_security::child_command(
                "/bin/true",
                0,
            )))
            .unwrap();
        let mut other = crate::process_security::child_command("/bin/true", 0)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while exits.recv().await.is_some() {
                children.reap_orphans();
                if !std::path::Path::new(&format!("/proc/{}", other.id())).exists() {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(other.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
        assert!(direct.wait().await.unwrap().success());
    }
}
