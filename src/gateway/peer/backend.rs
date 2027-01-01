//! The journal pins one backend before admission. Cleanup uses that pin even
//! after the profile is changed or removed. Only creation may start a guest.
use super::podman;
use crate::config::{GatewayConfig, PeerBackend};
use crate::gateway::modal::peer as modal;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::unix::pipe,
    process::Child,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub(super) fn did_not_start(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<modal::Unsettled>()
        .is_some_and(|e| !e.started)
}

// The Podman journal stores its identity fields directly. A Modal identity
// lives under its own key and never goes through the container resolver.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Pin {
    Podman(Box<podman::Pin>),
    Modal { modal: Box<modal::Pin> },
}

impl Pin {
    pub(super) fn reserve(
        cfg: &GatewayConfig,
        backend: PeerBackend,
        target: &str,
        instance: &str,
    ) -> Result<Self> {
        Ok(match backend {
            PeerBackend::Podman => Self::Podman(Box::default()),
            PeerBackend::Modal => Self::Modal {
                modal: Box::new(modal::pin(cfg, target, instance)?),
            },
        })
    }

    pub(super) fn backend(&self) -> PeerBackend {
        match self {
            Self::Podman(_) => PeerBackend::Podman,
            Self::Modal { .. } => PeerBackend::Modal,
        }
    }

    pub(super) async fn create(
        &self,
        cfg: &GatewayConfig,
        target: &str,
        instance: &str,
        cancel: CancellationToken,
        mut save: impl FnMut(Self) -> Result<()> + Send,
    ) -> Result<Guest> {
        ensure!(!cancel.is_cancelled(), "startup cancelled");
        match self {
            Self::Podman(_) => {
                let guest = podman::create(cfg, target, instance, |pin| {
                    save(Self::Podman(Box::new(pin.clone())))
                })
                .await?;
                Ok(Guest::Podman(Arc::new(guest)))
            }
            Self::Modal { modal } => {
                let guest = modal::create(cfg, modal, cancel, |pin| {
                    save(Self::Modal {
                        modal: Box::new(pin.clone()),
                    })
                })
                .await?;
                Ok(Guest::Modal(Arc::new(guest)))
            }
        }
    }

    pub(super) async fn retire(
        &self,
        cfg: &GatewayConfig,
        target: &str,
        instance: &str,
        mut save: impl FnMut(Self) -> Result<()> + Send,
    ) -> Result<()> {
        match self {
            Self::Podman(pin) => {
                podman::retire(cfg, target, instance, pin, |p| {
                    save(Self::Podman(Box::new(p.clone())))
                })
                .await
            }
            Self::Modal { modal } => modal::retire(cfg, modal).await,
        }
    }
}

#[derive(Clone)]
pub(super) enum Guest {
    Podman(Arc<podman::Guest>),
    Modal(Arc<modal::Guest>),
}

impl Guest {
    // A cancelled Modal task still owns its operation lock and can finish
    // recording a provider response. The registry is the only source of
    // new handles and closes admission before checking this condition.
    pub(super) fn in_use(&mut self) -> bool {
        match self {
            Self::Podman(guest) => Arc::get_mut(guest).is_none(),
            Self::Modal(guest) => Arc::get_mut(guest).is_none(),
        }
    }

    pub(super) async fn spawn(
        &self,
        operation: &str,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        input: bool,
    ) -> Result<Process> {
        match self {
            Self::Podman(guest) => Process::local(guest.spawn(argv, cwd, input).await?),
            Self::Modal(guest) => {
                Process::hosted(guest.clone(), operation.into(), argv, cwd, input)
            }
        }
    }
}

pub(super) struct Process {
    pub(super) stdin: Option<Box<dyn AsyncWrite + Unpin + Send>>,
    pub(super) stdout: Box<dyn AsyncRead + Unpin + Send>,
    pub(super) stderr: Box<dyn AsyncRead + Unpin + Send>,
    pub(super) exit: Exit,
}

impl Process {
    pub(super) fn local(mut child: Child) -> Result<Self> {
        let stdout = child.stdout.take().context("guest stdout missing")?;
        let stderr = child.stderr.take().context("guest stderr missing")?;
        Ok(Self {
            stdin: child.stdin.take().map(|i| Box::new(i) as _),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            exit: Exit::Local(child),
        })
    }

    // The helper's stream pump takes blocking descriptors. The HTTP side
    // uses nonblocking ends of the same bounded pipes. A command always gets
    // EOF on stdin, never the service's own stdin.
    fn hosted(
        guest: Arc<modal::Guest>,
        operation: String,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        input: bool,
    ) -> Result<Self> {
        let (stdin, read) = pipe::pipe()?;
        let (out, stdout) = pipe::pipe()?;
        let (err, stderr) = pipe::pipe()?;
        let cancel = CancellationToken::new();
        let streams = modal::Streams {
            stdin: Some(read.into_blocking_fd()?.into()),
            stdout: Some(out.into_blocking_fd()?.into()),
            stderr: Some(err.into_blocking_fd()?.into()),
            cancel: cancel.clone(),
            sender_failed: None,
        };
        let task = tokio::spawn(async move { guest.exec(&operation, argv, cwd, streams).await });
        Ok(Self {
            stdin: input.then_some(Box::new(stdin) as _),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            exit: Exit::Hosted { task, cancel },
        })
    }
}

pub(super) enum Exit {
    Local(Child),
    Hosted {
        task: JoinHandle<Result<i32>>,
        cancel: CancellationToken,
    },
}

impl Exit {
    pub(super) async fn wait(&mut self) -> Result<i32> {
        match self {
            Self::Local(child) => {
                let code = child.wait().await?.code().context("launcher signalled")?;
                // Podman reserves 125 for its own failures.
                ensure!(code != 125, "ambiguous runtime exit");
                Ok(code)
            }
            Self::Hosted { task, .. } => task.await?,
        }
    }
}

impl Drop for Exit {
    fn drop(&mut self) {
        match self {
            Self::Local(child) => {
                if let Some(pid) = child.id() {
                    // SAFETY: the unreaped child leads a private group. The
                    // rootless runtime helper may still own a pipe.
                    unsafe {
                        libc::killpg(pid as i32, libc::SIGKILL);
                    }
                }
            }
            Self::Hosted { cancel, .. } => cancel.cancel(),
        }
    }
}
