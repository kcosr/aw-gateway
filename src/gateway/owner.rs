//! The CLI alone owns this guest. Each process uses a separate backpressured
//! Unix stream. Never route RPCs, arbitrary commands or control tokens through
//! the client protocol.
use super::{Runtime, agent_client::read_agent_response, model::ReadyStatus};
use crate::agent_control::{
    ControlEnvelope, ControlRequest, OwnerParams, StreamParams, StreamProfile,
};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientRequest {
    instance: String,
    profile: String,
    size: Option<[u16; 2]>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    instance: String,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum OpenResult {
    Started { instance: String, pid: u32 },
    Refused { instance: String, refused: bool },
}

struct Owner {
    token: String,
    instance: String,
    profiles: BTreeMap<String, StreamProfile>,
    agent_pid: i64,
    socket: PathBuf,
    uid: u32,
    gid: u32,
}

// The mounted socket is mutable by the workspace user. Check the kernel's
// credentials on the connected descriptor before writing even the token.
pub(super) fn verify_agent(stream: &UnixStream, expected: Option<i64>) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let pid = stream
            .peer_cred()?
            .pid()
            .filter(|pid| *pid > 0)
            .context("missing peer PID")?;
        ensure!(Some(i64::from(pid)) == expected, "agent identity changed");
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (stream, expected);
        anyhow::bail!("owner requires Linux");
    }
}

impl Runtime {
    pub(super) async fn check_owner_engine(&self) -> anyhow::Result<()> {
        if let Some(expected) = &self.docker_owner_engine {
            ensure!(
                self.container_runtime.docker_owner_engine().await? == *expected,
                "Docker owner engine changed"
            );
        }
        Ok(())
    }

    pub(super) fn check_owner(&self) -> anyhow::Result<()> {
        ensure!(
            self.target.owner_profiles.is_some(),
            "target requires owner_profiles"
        );
        ensure!(
            self.identity.bootstrap_user == "root"
                && self.identity.user.uid != 0
                && self.identity.user.gid != 0
                && self.identity.session_uid == self.identity.user.uid
                && self.identity.session_gid == self.identity.user.gid,
            "owner requires a root agent and a non-root session matching the host UID and GID"
        );
        Ok(())
    }

    pub(super) async fn serve_owner(
        &self,
        ready: &ReadyStatus,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let profiles = self
            .target
            .owner_profiles
            .as_ref()
            .context("missing owner profiles")?;
        let endpoint = self
            .paths
            .control_sockets
            .owner_dir
            .as_ref()
            .context("missing owner state")?
            .join("owner.sock");
        let pty_slots = self
            .target
            .owner_pty_limit()
            .context("missing owner profiles")?;
        let token = self.control_token()?;
        let request = ControlEnvelope {
            id: json!("owner"),
            request: ControlRequest::Own(OwnerParams {
                token: token.clone(),
                pty_slots,
                profiles: profiles.clone(),
            }),
        };
        let (reply, mut owner) = self
            .send_typed_agent_request::<Enrollment>(&request, "could not claim agent")
            .await?;
        verify_agent(owner.get_ref(), ready.container_pid)?;
        let instance = reply.result.instance;
        ensure!(
            instance.len() == 32
                && instance
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid owner instance"
        );
        let target = Arc::new(Owner {
            instance,
            token,
            profiles: profiles.clone(),
            socket: self.agent_socket(),
            agent_pid: ready.container_pid.context("missing owner PID")?,
            uid: self.identity.user.uid,
            gid: self.identity.user.gid,
        });

        let input = Controller::new()?;
        let listener = UnixListener::bind(&endpoint)?;
        crate::fileutil::set_mode(&endpoint, 0o600)?;
        let hello = json!({"version":1,"endpoint":endpoint,"instance":target.instance,
            "pty_slots":pty_slots,"profiles":self.target.owner_profile_digests()});
        std::io::Write::write_all(
            &mut std::io::stdout().lock(),
            format!("{hello}\n").as_bytes(),
        )?;

        // Reserve extra connections for the worker, pending opens and streams
        // draining after exit. The guest enforces the exact profile limits.
        let max_connections = usize::from(pty_slots) + 20;
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => anyhow::bail!("owner interrupted"),
                _ = owner.read_u8() => anyhow::bail!("agent connection lost"),
                result = input.handback() => {
                    result?;
                    break;
                }
                completed = sessions.join_next(), if !sessions.is_empty() => {
                    // A refused stream ends that connection. Do not expose request details.
                    if let Some(result) = completed {
                        result.context("owner task failed")?;
                    }
                }
                accepted = listener.accept(), if sessions.len() < max_connections => {
                    let (client, _) = accepted?;
                    if client.peer_cred()?.uid() == target.uid {
                        let current = target.clone();
                        sessions.spawn(async move {
                            let _ = current.serve(client).await;
                        });
                    }
                }
            }
        }
        drop(listener);
        // Keep active streams visible to the agent until it confirms a clean handback.
        owner.write_all(&[1]).await?;
        let ack = timeout(Duration::from_secs(5), owner.read_u8())
            .await
            .context("owner handback timed out")?
            .context("agent did not confirm a clean handback")?;
        ensure!(ack == 1, "invalid owner handback");
        sessions.shutdown().await;
        Ok(())
    }
}

// A blocking tokio stdin thread would keep the command alive after guest loss.
pub(super) struct Controller(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);

impl Controller {
    pub(super) fn new() -> anyhow::Result<Self> {
        let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
        // SAFETY: the owned duplicate stays open and never changes during registration.
        Ok(Self(unsafe { tokio::io::unix::AsyncFd::register(fd) }?))
    }

    pub(super) async fn handback(&self) -> anyhow::Result<()> {
        let _ready = self.0.readable().await?;
        let mut byte = [0u8; 1];
        // SAFETY: this is the only consumer and the buffer holds one writable byte.
        let n = unsafe { libc::read(self.0.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
        ensure!(n == 1 && byte == [1], "owner caller disconnected");
        Ok(())
    }
}

pub(super) async fn read_request(
    client: &mut UnixStream,
    instance: &str,
    profiles: &BTreeMap<String, StreamProfile>,
    token: &str,
) -> anyhow::Result<StreamParams> {
    let mut buf = vec![0; client.read_u16().await? as usize];
    client.read_exact(&mut buf).await?;
    decode_request(&buf, instance, profiles, token)
}

fn decode_request(
    buf: &[u8],
    instance: &str,
    profiles: &BTreeMap<String, StreamProfile>,
    token: &str,
) -> anyhow::Result<StreamParams> {
    let client: ClientRequest = serde_json::from_slice(buf)?;
    ensure!(client.instance == instance, "owner changed");
    let profile = profiles.get(&client.profile).context("unknown profile")?;
    let params = StreamParams {
        token: token.to_owned(),
        profile: client.profile,
        instance: client.instance,
        size: client.size,
        env: client.env,
        cwd: client.cwd,
    };
    profile.validate_request(&params)?;
    Ok(params)
}

impl Owner {
    async fn open(&self, client: &mut UnixStream) -> anyhow::Result<Option<BufReader<UnixStream>>> {
        let params = read_request(client, &self.instance, &self.profiles, &self.token).await?;
        let request = ControlEnvelope {
            id: json!("process"),
            request: ControlRequest::OpenStream(params),
        };
        crate::runtime::socket_is_safe_for(&self.socket, self.uid, self.gid)?;
        let mut guest = UnixStream::connect(&self.socket).await?;
        verify_agent(&guest, Some(self.agent_pid))?;
        let mut hello = serde_json::to_vec(&request)?;
        hello.push(b'\n');
        guest.write_all(&hello).await?;
        let mut guest = BufReader::new(guest);
        let line = read_agent_response(&mut guest).await?;
        let result = Runtime::parse_agent_control_success::<OpenResult>(&line)?.result;
        let started = match &result {
            OpenResult::Started { instance, pid } => {
                ensure!(
                    *instance == self.instance && *pid > 1,
                    "invalid child identity"
                );
                true
            }
            OpenResult::Refused { instance, refused } => {
                ensure!(
                    *instance == self.instance
                        && *refused
                        && matches!(
                            request.request,
                            ControlRequest::OpenStream(StreamParams { size: Some(_), .. })
                        ),
                    "invalid terminal refusal"
                );
                false
            }
        };
        let mut response = serde_json::to_vec(&result)?;
        response.push(b'\n');
        client.write_all(&response).await?;
        Ok(started.then_some(guest))
    }

    async fn serve(&self, mut client: UnixStream) -> anyhow::Result<()> {
        let Some(mut guest) = timeout(Duration::from_secs(5), self.open(&mut client)).await??
        else {
            return Ok(());
        };
        {
            let (mut cr, mut cw) = client.split();
            let (mut gr, mut gw) = tokio::io::split(&mut guest);
            let output = tokio::io::copy(&mut gr, &mut cw);
            tokio::pin!(output);
            tokio::select! {
                result = tokio::io::copy(&mut cr, &mut gw) => {
                    match result {
                        // The controller uses a frame for stdin EOF. Socket EOF means loss.
                        Ok(_) => return Ok(()),
                        // A late keystroke can cross the exit frame. Finish relaying it.
                        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                            timeout(Duration::from_secs(3), output).await??;
                        }
                        Err(err) => return Err(err.into()),
                    }
                },
                result = &mut output => { result?; },
            }
        }
        // Let the agent release its slot immediately. Half-close toward the
        // client and absorb any in-flight input until it observes the exit.
        drop(guest);
        client.shutdown().await?;
        let _ = timeout(
            Duration::from_secs(1),
            tokio::io::copy(&mut client, &mut tokio::io::sink()),
        )
        .await;
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
