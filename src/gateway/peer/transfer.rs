//! Stream one file transfer between an HTTP request and the guest copier. The
//! admitted operation owns the guest side and outlives the request, so a lost
//! client can neither publish a partial upload nor leave the copier running.
use super::super::copy::{GUEST, validate_relative};
use super::web::{control, identifier, key};
use super::{Admission, Error, Job, Outcome, Owner, Reply, Status};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io, path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::{io::StreamReader, sync::CancellationToken};

#[cfg(test)]
mod tests;

const MAX_START: usize = 16 * 1024;
const MAX_FILTERS: usize = 4096;
const CHUNK: usize = 64 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(15);
// A client that moves nothing for this long is gone. An interrupted copier
// gets the same time to clean up before its guest is given up.
const STALL: Duration = Duration::from_secs(60);

// The same records as command output, without its retained tail.
const FRAME_DATA: u8 = 1;
const FRAME_HEARTBEAT: u8 = 3;
const FRAME_FINAL: u8 = 4;
const FRAME_HEADER: usize = 13;

// The copier gives these reasons before it publishes. Removing its staging
// directory afterwards could fail the same way only if another guest process
// interfered. A plain I/O error says too little, so that one stays unknown.
const REFUSALS: [&str; 7] = [
    "invalid_path",
    "invalid_stream",
    "limit_exceeded",
    "path_not_found",
    "destination_exists",
    "permission_denied",
    "no_space",
];

type Frames = mpsc::Sender<io::Result<Bytes>>;

/// Both requests begin with `[length: u32 BE][JSON]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    instance: String,
    revision: usize,
    operation_id: String,
    path: String,
    basename: String,
    compress: bool,
    filtered: bool,
}

impl Start {
    async fn read(input: &mut (impl AsyncRead + Unpin)) -> Reply<Self> {
        let header = async {
            let length = input.read_u32().await? as usize;
            ensure!(length <= MAX_START, "transfer header is too long");
            let mut json = vec![0; length];
            input.read_exact(&mut json).await?;
            Ok::<Self, anyhow::Error>(serde_json::from_slice(&json)?)
        };
        match timeout(START_TIMEOUT, header).await {
            Ok(Ok(start)) => Ok(start),
            _ => Err(Error::Bad),
        }
    }

    /// Read `[length: u32 BE][rules]` or nothing, then the end of the request.
    /// The guest would wait for the rest of a short packet, and take an extra
    /// byte as cancellation.
    async fn filters(&self, input: impl AsyncRead + Unpin) -> Reply<Vec<u8>> {
        let mut packet = Vec::new();
        let mut input = input.take(MAX_FILTERS as u64 + 1);
        let read = timeout(START_TIMEOUT, input.read_to_end(&mut packet)).await;
        let expected = match packet.split_first_chunk::<4>() {
            Some((length, rules)) => {
                self.filtered
                    && packet.len() <= MAX_FILTERS
                    && u32::from_be_bytes(*length) as usize == rules.len()
            }
            None => !self.filtered && packet.is_empty(),
        };
        if !expected || !matches!(read, Ok(Ok(_))) {
            return Err(Error::Bad);
        }
        Ok(packet)
    }

    /// Build the copier invocation for a path strictly inside the workspace.
    fn argv(&self, workspace: &path::Path, state_dir: &str, upload: bool) -> Reply<Vec<String>> {
        let inner = self.path.strip_prefix('/').ok_or(Error::Bad)?;
        for name in [inner.strip_suffix('/').unwrap_or(inner), &self.basename] {
            validate_relative(name).map_err(|_| Error::Bad)?;
        }
        let mut file = path::PathBuf::from(&self.path);
        if upload && self.path.ends_with('/') {
            file.push(&self.basename);
        }
        // A templated name could match anything beside it. This also refuses
        // the workspace itself, which contains the state directory.
        let mut state = workspace.to_path_buf();
        state.extend(state_dir.split('/').take_while(|part| !part.contains('{')));
        if !file.starts_with(workspace)
            || file.starts_with(&state)
            || state.starts_with(&file)
            || self.basename.contains('/')
            || (upload && self.filtered)
            || (!upload && file.file_name() != Some(self.basename.as_ref()))
        {
            return Err(Error::Bad);
        }
        let mode = match (upload, self.filtered) {
            (true, _) => "receive",
            (false, true) => "send-filtered",
            (false, false) => "send",
        };
        let compression = if self.compress { "gzip" } else { "none" };
        Ok([
            "python3",
            "-I",
            "-B",
            "-S",
            "-c",
            GUEST,
            mode,
            &self.path,
            &self.basename,
            compression,
        ]
        .map(str::to_owned)
        .into())
    }

    /// Check the grant and the path, then record the operation. The caller must
    /// start the task that settles it before returning to async code, because
    /// a dropped request would otherwise leave the session busy.
    fn admit(self, owner: &Owner, key: &str, upload: bool) -> Reply<(Job, Vec<String>, String)> {
        identifier(&self.operation_id)?;
        let kind = if upload { "upload" } else { "download" };
        let profile = owner.inspect(key, |s| Ok(s.record.profile.clone()))?;
        let profile = owner.settings.profiles.get(&profile).ok_or(Error::Denied)?;
        if !profile.allows(kind) {
            return Err(Error::Denied);
        }
        let target = owner.cfg.effective_target(&profile.target)?;
        let workspace = target
            .workspace
            .container_path
            .as_deref()
            .map(path::Path::new)
            .or(target.container_home.as_deref())
            .context("the target has no workspace path")?;
        let argv = self.argv(workspace, &target.workspace.state_dir, upload)?;
        let request = Admission {
            instance: self.instance,
            revision: self.revision,
            operation_id: self.operation_id,
        };
        let job = owner.admit(key, &request, kind)?;
        Ok((job, argv, request.operation_id))
    }
}

/// The runtime client leads a private group. Its rootless helper can hold a
/// pipe, so nothing in the group may outlive a transfer that did not settle.
struct Client(Child);

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            // SAFETY: the child has not been reaped, so its group is still ours.
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
    }
}

fn reader(body: Body) -> impl AsyncRead + Unpin + Send + 'static {
    StreamReader::new(
        body.into_data_stream()
            .map(|chunk| chunk.map_err(io::Error::other)),
    )
}

pub(super) async fn upload(
    State(owner): State<Arc<Owner>>,
    Extension(caller): Extension<String>,
    Path(sid): Path<String>,
    body: Body,
) -> Reply<Response> {
    let key = key(&caller, &sid)?;
    let mut input = reader(body);
    let start = Start::read(&mut input).await?;
    let (done, receipt) = oneshot::channel();
    control(move || {
        let (job, argv, id) = start.admit(&owner, &key, true)?;
        tokio::spawn(async move {
            let work = async {
                let client = Client(job.guest.spawn(argv, None, true).await?);
                receive(client, input).await
            };
            let result = guarded(&job.cancel, owner.settings.command_timeout, work).await;
            drop(job);
            let _ = done.send(settle(owner, key, id, result).await);
        });
        Ok(())
    })
    .await?;
    let operation = receipt.await.map_err(|_| Error::Unavailable)??;
    Ok(Json(operation).into_response())
}

pub(super) async fn download(
    State(owner): State<Arc<Owner>>,
    Extension(caller): Extension<String>,
    Path(sid): Path<String>,
    body: Body,
) -> Reply<Response> {
    let key = key(&caller, &sid)?;
    let mut input = reader(body);
    let start = Start::read(&mut input).await?;
    let filters = start.filters(input).await?;
    let (frames, queue) = mpsc::channel(4);
    control(move || {
        let (job, argv, id) = start.admit(&owner, &key, false)?;
        tokio::spawn(async move {
            let mut sent = 0;
            let work = async {
                let client = Client(job.guest.spawn(argv, None, true).await?);
                send(client, &filters, &frames, &mut sent).await
            };
            let result = guarded(&job.cancel, owner.settings.command_timeout, work).await;
            drop(job);
            // Without a saved outcome, break the response instead of ending it.
            let last = match settle(owner, key, id, result).await {
                Ok(operation) => Ok(frame(FRAME_FINAL, sent, operation.to_string().as_bytes())),
                Err(_) => Err(io::Error::other("download did not settle")),
            };
            let _ = timeout(STALL, frames.send(last)).await;
        });
        Ok(())
    })
    .await?;
    let body = Body::from_stream(stream::unfold(queue, |mut queue| async move {
        let frame = queue.recv().await?;
        Some((frame, queue))
    }));
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::CONTENT_ENCODING, "identity"),
    ];
    Ok((headers, body).into_response())
}

/// An error means the outcome is unknown, and the owner discards the guest.
async fn guarded(
    cancel: &CancellationToken,
    limit: Duration,
    work: impl Future<Output = Result<Outcome>>,
) -> Result<Outcome> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("transfer cancelled"),
        () = tokio::time::sleep(limit) => Err(super::Limit::Timeout.into()),
        result = work => result,
    }
}

/// Save the outcome before anyone hears of it. A cancelled session also covers
/// a receipt that could not be saved.
async fn settle(
    owner: Arc<Owner>,
    key: String,
    id: String,
    result: Result<Outcome>,
) -> Reply<Value> {
    control(move || {
        owner.complete(&key, result);
        owner.inspect(&key, |s| {
            s.record
                .operations
                .iter()
                .find(|op| op.operation_id == id && op.status == Status::Exited)
                .filter(|_| !s.cancel.is_cancelled())
                .map(|op| json!(op))
                .ok_or(Error::Unavailable)
        })
    })
    .await
}

async fn receive(mut client: Client, input: impl AsyncRead + Unpin) -> Result<Outcome> {
    let mut stdin = client.0.stdin.take().context("guest stdin missing")?;
    let stdout = client.0.stdout.take().context("guest stdout missing")?;
    let stderr = client.0.stderr.take().context("guest stderr missing")?;
    let released = feed(input, &mut stdin).await;
    drop(stdin);
    let exit = finish(&mut client, stdout, stderr);
    let (code, ack, note) = if released {
        exit.await?
    } else {
        timeout(STALL, exit)
            .await
            .context("interrupted upload did not settle")??
    };
    let ack = match code {
        0 => {
            ensure!(released && ack.len() == 32, "unexpected upload receipt");
            Some(ack.iter().map(|byte| format!("{byte:02x}")).collect())
        }
        // Podman could not start the copier, or the copier lacked the end of
        // the stream, or it says why it refused. Nothing was published.
        126 | 127 => None,
        _ if !released => None,
        _ => {
            ensure!(
                REFUSALS
                    .iter()
                    .any(|reason| note == format!("AWCP:{reason}\n").as_bytes()),
                "upload may have been published without a receipt"
            );
            None
        }
    };
    Ok(Outcome { code, ack })
}

/// Hold back the latest chunk until HTTP framing proves that the client sent
/// everything. Returns whether the guest received the complete request.
async fn feed(mut input: impl AsyncRead + Unpin, stdin: &mut ChildStdin) -> bool {
    let mut held = Vec::with_capacity(CHUNK);
    let mut next = Vec::with_capacity(CHUNK);
    loop {
        let Ok(Ok(length)) = timeout(STALL, input.read_buf(&mut next)).await else {
            return false;
        };
        // This fails once the copier has refused the stream and exited.
        if stdin.write_all(&held).await.is_err() {
            return false;
        }
        if length == 0 {
            return true;
        }
        held.clear();
        std::mem::swap(&mut held, &mut next);
    }
}

async fn send(
    mut client: Client,
    filters: &[u8],
    frames: &Frames,
    sent: &mut u64,
) -> Result<Outcome> {
    let mut stdin = client.0.stdin.take().context("guest stdin missing")?;
    let mut stdout = client.0.stdout.take().context("guest stdout missing")?;
    let stderr = client.0.stderr.take().context("guest stderr missing")?;
    // This only fails if the copier already exited. Its exit code says why.
    let _ = stdin.write_all(filters).await;
    let (code, ..) = if relay(&mut stdout, frames, sent).await? {
        // The copier takes the end of its input as cancellation.
        let exit = finish(&mut client, stdout, stderr).await?;
        drop(stdin);
        exit
    } else {
        drop(stdin);
        timeout(STALL, finish(&mut client, stdout, stderr))
            .await
            .context("interrupted download did not settle")??
    };
    Ok(Outcome { code, ack: None })
}

/// Returns false when the client left or stopped reading.
async fn relay(
    stdout: &mut (impl AsyncRead + Unpin),
    frames: &Frames,
    sent: &mut u64,
) -> Result<bool> {
    let mut chunk = vec![0; CHUNK];
    loop {
        let read = tokio::select! {
            biased;
            () = frames.closed() => return Ok(false),
            read = timeout(HEARTBEAT, stdout.read(&mut chunk)) => read,
        };
        let next = match read {
            Err(_) => frame(FRAME_HEARTBEAT, *sent, &[]),
            Ok(length) => match length? {
                0 => return Ok(true),
                length => frame(FRAME_DATA, *sent, &chunk[..length]),
            },
        };
        *sent += (next.len() - FRAME_HEADER) as u64;
        if !matches!(timeout(STALL, frames.send(Ok(next))).await, Ok(Ok(()))) {
            return Ok(false);
        }
    }
}

fn frame(kind: u8, offset: u64, payload: &[u8]) -> Bytes {
    let mut frame = Vec::with_capacity(FRAME_HEADER + payload.len());
    frame.push(kind);
    frame.extend(offset.to_be_bytes());
    frame.extend((payload.len() as u32).to_be_bytes());
    frame.extend(payload);
    frame.into()
}

/// Take the exit code once both pipes have closed. The copier writes at most
/// one line to stderr, so that can wait in the pipe.
async fn finish(
    client: &mut Client,
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    let output = drain(stdout).await?;
    let note = drain(stderr).await?;
    let status = client.0.wait().await?;
    let code = status.code().context("copy client was signalled")?;
    // Podman reserves 125 for its own failures.
    ensure!(code != 125, "ambiguous runtime exit");
    Ok((code, output, note))
}

/// Read to the end, but keep only enough to recognize a receipt or a reason.
async fn drain(mut pipe: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut prefix = Vec::new();
    (&mut pipe).take(128).read_to_end(&mut prefix).await?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(prefix)
}
