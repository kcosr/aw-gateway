//! AWCP1 client transport over the peer execution HTTP API.
//!
//! Reuses local scan, filters, gzip/AWCP1 codec, digest check and atomic
//! publication in `Transfer` while streaming over verified identity HTTP.
use super::paths::Plan;
use super::transport::Transfer;
use crate::config::GatewayConfig;
use anyhow::{Context, Result, bail, ensure};
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio_util::io::{ReaderStream, StreamReader};
use tokio_util::sync::CancellationToken;

const MAX_HEADER_JSON: usize = 16 * 1024;
const MAX_FILTER_PACKET: usize = 4096;
const MAX_RECEIPT_BYTES: usize = 64 * 1024;
const PIPE_CHUNK: usize = 64 * 1024;
const FRAME_STDOUT: u8 = 1;
const FRAME_HEARTBEAT: u8 = 3;
const FRAME_FINAL: u8 = 4;
const RECOVERY_POLLS: usize = 20;
const RECOVERY_DELAY: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
struct Admission {
    instance: String,
    revision: u64,
    operation_id: String,
}

#[derive(Serialize)]
struct CopyHeader<'a> {
    instance: &'a str,
    revision: u64,
    operation_id: &'a str,
    path: &'a str,
    basename: &'a str,
    compress: bool,
    filtered: bool,
}

#[derive(Deserialize)]
struct Receipt {
    status: String,
    exit_code: Option<i32>,
    #[serde(default)]
    ack: Option<String>,
    operation_id: String,
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: caller exclusively owns `fd` before wrapping it in Tokio's pipe adapter.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn encode_header(
    admission: &Admission,
    plan: &Plan,
    compress: bool,
    filtered: bool,
) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(&CopyHeader {
        instance: &admission.instance,
        revision: admission.revision,
        operation_id: &admission.operation_id,
        path: &plan.guest,
        basename: &plan.basename,
        compress,
        filtered,
    })?;
    ensure!(
        json.len() <= MAX_HEADER_JSON,
        "peer copy metadata exceeds {MAX_HEADER_JSON} bytes"
    );
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

fn decode_hex_digest(hex: &str) -> Result<[u8; 32]> {
    let bytes = hex.as_bytes();
    ensure!(bytes.len() == 64, "invalid upload acknowledgement digest");
    let nibble = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            _ => bail!("invalid upload acknowledgement digest"),
        }
    };
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Ok(out)
}

fn check_identity_encoding(response: &Response) -> Result<()> {
    for value in response.headers().get_all(header::CONTENT_ENCODING) {
        ensure!(
            value == "identity",
            "unexpected HTTP content encoding on peer copy response"
        );
    }
    Ok(())
}

async fn read_bounded(response: Response, limit: usize) -> Result<Vec<u8>> {
    check_identity_encoding(&response)?;
    let bytes = tokio::time::timeout(
        Duration::from_secs(15),
        axum::body::to_bytes(response.into_body(), limit),
    )
    .await
    .context("peer receipt timed out")??;
    Ok(bytes.to_vec())
}

fn parse_receipt(bytes: &[u8], expected_op: &str) -> Result<Receipt> {
    let receipt: Receipt = serde_json::from_slice(bytes).context("parse peer copy receipt")?;
    ensure!(
        receipt.operation_id == expected_op,
        "peer copy receipt operation mismatch"
    );
    Ok(receipt)
}

fn build_post(uri: &str, body: Body) -> Result<Request<Body>> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_ENCODING, "identity")
        .body(body)
        .context("build peer copy request")
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn upload_body(
    prefix: Vec<u8>,
    stdin: std::fs::File,
    sender_failed: CancellationToken,
    abort: CancellationToken,
) -> Result<Body> {
    let fd = OwnedFd::from(stdin);
    set_nonblocking(fd.as_raw_fd()).context("configure peer upload pipe")?;
    let reader = pipe::Receiver::from_owned_fd(fd).context("open peer upload pipe")?;
    let chunks = ReaderStream::with_capacity(reader, PIPE_CHUNK);

    struct UploadStream {
        prefix: Option<Bytes>,
        chunks: ReaderStream<pipe::Receiver>,
        sender_failed: CancellationToken,
        abort: CancellationToken,
    }

    let state = UploadStream {
        prefix: Some(Bytes::from(prefix)),
        chunks,
        sender_failed,
        abort,
    };

    let body = stream::unfold(state, |mut state| async move {
        if state.abort.is_cancelled() {
            return None;
        }
        if state.sender_failed.is_cancelled() {
            return Some((
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "local upload source failed",
                )),
                state,
            ));
        }
        if let Some(prefix) = state.prefix.take() {
            return Some((Ok(prefix), state));
        }
        tokio::select! {
            biased;
            () = state.abort.cancelled() => None,
            () = state.sender_failed.cancelled() => Some((
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "local upload source failed",
                )),
                state,
            )),
            next = state.chunks.next() => match next {
                Some(Ok(bytes)) => Some((Ok(bytes), state)),
                Some(Err(err)) => Some((Err(err), state)),
                None if state.sender_failed.is_cancelled() => Some((
                    Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "local upload source failed",
                    )),
                    state,
                )),
                None => None,
            },
        }
    });
    Ok(Body::from_stream(body))
}

async fn recover_upload_receipt<S, Fut>(sid: &str, operation_id: &str, send: &S) -> Result<Receipt>
where
    S: Fn(Request<Body>) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let uri = format!("/api/v2/sessions/{sid}/operations/{operation_id}");
    for attempt in 0..RECOVERY_POLLS {
        let req = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(Body::empty())
            .context("build upload recovery request")?;
        let response = send(req)
            .await
            .context("lost upload response; unable to query operation status")?;
        if response.status() != StatusCode::OK {
            bail!(
                "upload outcome uncertain (status HTTP {}); inspect operation {operation_id}",
                response.status().as_u16()
            );
        }
        let bytes = read_bounded(response, MAX_RECEIPT_BYTES).await?;
        let receipt = parse_receipt(&bytes, operation_id)?;
        if receipt.status != "running" {
            return Ok(receipt);
        }
        if attempt + 1 < RECOVERY_POLLS {
            tokio::time::sleep(RECOVERY_DELAY).await;
        }
    }
    bail!("upload still running after lost response; inspect operation {operation_id}")
}

async fn run_upload<S, Fut>(
    sid: &str,
    admission: &Admission,
    plan: &Plan,
    compress: bool,
    transfer: Transfer,
    send: S,
) -> Result<i32>
where
    S: Fn(Request<Body>) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let Transfer {
        stdin,
        mut stdout,
        stderr,
        completion,
    } = transfer;
    drop(stderr);

    let abort = CancellationToken::new();
    let _abort_guard = CancelOnDrop(abort.clone());
    let sender_failed = completion.sender_failed.clone();

    let result = async {
        let prefix = encode_header(admission, plan, compress, false)?;
        let body = upload_body(prefix, stdin, sender_failed.clone(), abort.clone())?;
        let req = build_post(&format!("/api/v2/sessions/{sid}/upload"), body)?;
        let receipt = match send(req).await {
            Ok(response) => {
                abort.cancel();
                let status = response.status();
                if status != StatusCode::OK {
                    bail!("peer upload failed (HTTP {})", status.as_u16());
                }
                // Headers can arrive before a broken connection loses the
                // receipt. Ask about this operation without resending data.
                match read_bounded(response, MAX_RECEIPT_BYTES)
                    .await
                    .and_then(|bytes| parse_receipt(&bytes, &admission.operation_id))
                {
                    Ok(receipt) => receipt,
                    Err(_) => recover_upload_receipt(sid, &admission.operation_id, &send).await?,
                }
            }
            Err(error) => {
                abort.cancel();
                if sender_failed.is_cancelled() {
                    return Err(error);
                }
                recover_upload_receipt(sid, &admission.operation_id, &send).await?
            }
        };
        if receipt.status != "exited" {
            bail!("peer upload did not exit cleanly ({})", receipt.status);
        }
        let code = receipt
            .exit_code
            .context("peer upload receipt missing exit_code")?;
        if code == 0 {
            let hex = receipt
                .ack
                .as_deref()
                .context("peer upload receipt missing acknowledgement digest")?;
            let digest = decode_hex_digest(hex)?;
            stdout
                .write_all(&digest)
                .context("deliver upload acknowledgement")?;
        }
        Ok(code)
    }
    .await;

    // Close the ACK pipe before joining Transfer so failed uploads never stall.
    abort.cancel();
    drop(stdout);
    completion.finish(result).await
}

async fn run_download<S, Fut>(
    sid: &str,
    admission: &Admission,
    plan: &Plan,
    compress: bool,
    filter_packet: Option<Vec<u8>>,
    transfer: Transfer,
    send: S,
) -> Result<i32>
where
    S: Fn(Request<Body>) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let Transfer {
        stdin,
        stdout,
        stderr,
        completion,
    } = transfer;
    drop(stderr);
    let _stdin = stdin;

    let cancel = completion.cancel.clone();
    let result = async {
        let filtered = filter_packet.is_some();
        let mut body = encode_header(admission, plan, compress, filtered)?;
        if let Some(packet) = filter_packet {
            ensure!(
                packet.len() <= MAX_FILTER_PACKET,
                "download filter packet exceeds {MAX_FILTER_PACKET} bytes"
            );
            body.extend_from_slice(&packet);
        }

        let req = build_post(
            &format!("/api/v2/sessions/{sid}/download"),
            Body::from(body),
        )?;
        let response = send(req).await?;
        let status = response.status();
        if status != StatusCode::OK {
            bail!("peer download failed (HTTP {})", status.as_u16());
        }
        check_identity_encoding(&response)?;

        let fd = OwnedFd::from(stdout);
        set_nonblocking(fd.as_raw_fd()).context("configure peer download pipe")?;
        let mut sink = pipe::Sender::from_owned_fd(fd).context("open peer download pipe")?;

        let map_err: fn(Result<Bytes, axum::Error>) -> io::Result<Bytes> =
            |chunk| chunk.map_err(io::Error::other);
        let mut reader = StreamReader::new(response.into_body().into_data_stream().map(map_err));

        let mut expected_offset = 0u64;
        loop {
            let (kind, offset, payload) = tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("file transfer canceled"),
                frame = tokio::time::timeout(Duration::from_secs(60),crate::gateway::peer::read_frame(&mut reader)) => frame.context("peer download stalled")??,
            };
            match kind {
                FRAME_STDOUT => {
                    ensure!(
                        offset == expected_offset,
                        "unexpected download frame offset"
                    );
                    expected_offset = expected_offset
                        .checked_add(payload.len() as u64)
                        .context("download offset overflow")?;
                    if !payload.is_empty() {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => bail!("file transfer canceled"),
                            written = sink.write_all(&payload) => {
                                written.context("write download stream")?;
                            }
                        }
                    }
                }
                FRAME_HEARTBEAT => {
                    ensure!(
                        offset == expected_offset && payload.is_empty(),
                        "invalid download heartbeat frame"
                    );
                }
                FRAME_FINAL => {
                    ensure!(offset == expected_offset, "download final offset mismatch");
                    // Require clean HTTP completion with no trailing bytes after the final record.
                    let mut trailing = [0u8; 1];
                    let extra = tokio::select! {
                        biased;
                        () = cancel.cancelled() => bail!("file transfer canceled"),
                        read = reader.read(&mut trailing) => read.context("confirm download EOF")?,
                    };
                    ensure!(extra == 0, "trailing bytes after final download frame");
                    drop(sink);
                    let receipt = parse_receipt(&payload, &admission.operation_id)?;
                    if receipt.status != "exited" {
                        bail!("peer download did not exit cleanly ({})", receipt.status);
                    }
                    let code = receipt
                        .exit_code
                        .context("peer download receipt missing exit_code")?;
                    return Ok(code);
                }
                other => bail!("unexpected download frame kind {other}"),
            }
        }
    }
    .await;

    completion.finish(result).await
}

pub(super) async fn copy(
    cfg: &GatewayConfig,
    plan: &Plan,
    sid: &str,
    compress: bool,
    filter_packet: Option<Vec<u8>>,
    transfer: Transfer,
) -> Result<i32> {
    let target = plan.target.as_str();
    let admission_json: Value = match crate::gateway::peer::client_admission(cfg, target, sid).await
    {
        Ok(value) => value,
        Err(error) => {
            let Transfer {
                stdin,
                stdout,
                stderr,
                completion,
            } = transfer;
            drop((stdin, stdout, stderr));
            return completion.finish(Err(error)).await;
        }
    };
    let admission: Admission =
        match serde_json::from_value(admission_json).context("parse peer copy admission") {
            Ok(admission) => admission,
            Err(error) => {
                let Transfer {
                    stdin,
                    stdout,
                    stderr,
                    completion,
                } = transfer;
                drop((stdin, stdout, stderr));
                return completion.finish(Err(error)).await;
            }
        };

    let send = |request: Request<Body>| crate::gateway::peer::client_request(cfg, target, request);
    if plan.upload {
        run_upload(sid, &admission, plan, compress, transfer, send).await
    } else {
        run_download(
            sid,
            &admission,
            plan,
            compress,
            filter_packet,
            transfer,
            send,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CopyArgs;
    use crate::gateway::copy::{filters::Rules, send};
    use flate2::{Compression, read::GzDecoder, write::GzEncoder};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    fn frame(kind: u8, offset: u64, payload: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(13 + payload.len());
        buf.push(kind);
        buf.extend_from_slice(&offset.to_be_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(payload);
        buf
    }

    fn test_admission() -> Admission {
        Admission {
            instance: "inst-1".into(),
            revision: 3,
            operation_id: "op-1".into(),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn build_dir_awcp(file_name: &str, content: &[u8], compress: bool) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"AWCP1");
        raw.push(b'D');
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(&0u64.to_be_bytes());
        raw.extend_from_slice(&0u64.to_be_bytes());
        raw.push(b'F');
        raw.extend_from_slice(&(file_name.len() as u32).to_be_bytes());
        raw.extend_from_slice(&(content.len() as u64).to_be_bytes());
        raw.extend_from_slice(&1_700_000_000_000_000_000u64.to_be_bytes());
        raw.extend_from_slice(file_name.as_bytes());
        raw.extend_from_slice(content);
        raw.push(b'E');
        let digest = Sha256::digest(&raw);
        raw.extend_from_slice(&digest);
        if !compress {
            return raw;
        }
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        enc.finish().unwrap()
    }

    #[tokio::test]
    async fn upload_streams_header_and_verifies_digest_including_lost_reply_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("data.bin");
        let content: Vec<u8> = (0u8..=255).cycle().take(90 * 1024).collect();
        fs::write(&src, &content).unwrap();

        let args = CopyArgs {
            source: src.to_str().unwrap().into(),
            destination: "farm:/work/src/".into(),
            session_id: Some("sid1".into()),
            compress: true,
            exclude: vec![],
            exclude_from: vec![],
            gitignore: false,
        };
        let plan = Plan::parse(&args).unwrap();

        for lost_reply in ["no", "headers", "body"] {
            let source = send::scan_filtered(&plan.host, None).unwrap();
            let transfer =
                Transfer::new(Some(source), None, plan.upload_destination(), true).unwrap();
            let saved_receipt = Arc::new(Mutex::new(None::<Value>));
            let saved = Arc::clone(&saved_receipt);

            let code = run_upload(
                "sid1",
                &test_admission(),
                &plan,
                true,
                transfer,
                move |req| {
                    let saved = Arc::clone(&saved);
                    async move {
                        if req.method() == Method::GET {
                            assert_eq!(req.uri().path(), "/api/v2/sessions/sid1/operations/op-1");
                            let receipt = saved.lock().unwrap().clone().unwrap();
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(serde_json::to_vec(&receipt).unwrap()))
                                .unwrap());
                        }
                        assert_eq!(req.uri().path(), "/api/v2/sessions/sid1/upload");
                        assert_eq!(
                            req.headers().get(header::CONTENT_ENCODING).unwrap(),
                            "identity"
                        );
                        let mut stream = req.into_body().into_data_stream();
                        let mut all = Vec::new();
                        while let Some(chunk) = stream.next().await {
                            all.extend_from_slice(&chunk.unwrap());
                        }
                        let hdr_len = u32::from_be_bytes(all[..4].try_into().unwrap()) as usize;
                        let hdr: Value = serde_json::from_slice(&all[4..4 + hdr_len]).unwrap();
                        assert_eq!(hdr["path"], "/work/src/");
                        assert_eq!(hdr["basename"], "data.bin");
                        assert_eq!(hdr["compress"], true);
                        assert_eq!(hdr["filtered"], false);

                        let mut dec = GzDecoder::new(&all[4 + hdr_len..]);
                        let mut raw = Vec::new();
                        dec.read_to_end(&mut raw).unwrap();
                        let digest = &raw[raw.len() - 32..];
                        assert_eq!(Sha256::digest(&raw[..raw.len() - 32]).as_slice(), digest);
                        let receipt = json!({
                            "operation_id": "op-1",
                            "status": "exited",
                            "exit_code": 0,
                            "ack": hex(digest),
                        });
                        *saved.lock().unwrap() = Some(receipt.clone());
                        if lost_reply == "headers" {
                            bail!("simulated lost response");
                        }
                        if lost_reply == "body" {
                            return Ok(Response::new(Body::from("{")));
                        }
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .body(Body::from(serde_json::to_vec(&receipt).unwrap()))
                            .unwrap())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
        }
    }

    #[tokio::test]
    async fn upload_rejects_mismatched_digest() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("f.txt");
        fs::write(&src, b"hello").unwrap();
        let args = CopyArgs {
            source: src.to_str().unwrap().into(),
            destination: "farm:/work/f.txt".into(),
            session_id: Some("sid1".into()),
            compress: false,
            exclude: vec![],
            exclude_from: vec![],
            gitignore: false,
        };
        let plan = Plan::parse(&args).unwrap();
        let source = send::scan_filtered(&plan.host, None).unwrap();
        let transfer = Transfer::new(Some(source), None, plan.upload_destination(), false).unwrap();

        let err = run_upload(
            "sid1",
            &test_admission(),
            &plan,
            false,
            transfer,
            |req| async move {
                let mut stream = req.into_body().into_data_stream();
                while stream.next().await.is_some() {}
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "operation_id": "op-1",
                            "status": "exited",
                            "exit_code": 0,
                            "ack": "0".repeat(64),
                        }))
                        .unwrap(),
                    ))
                    .unwrap())
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("digest mismatch"));
    }

    #[tokio::test]
    async fn download_streams_frames_with_filters_heartbeat_and_publishes_only_on_clean_final() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("out");
        let args = CopyArgs {
            source: "farm:/work/out".into(),
            destination: dst.to_str().unwrap().into(),
            session_id: Some("sid1".into()),
            compress: true,
            exclude: vec!["*.tmp".into()],
            exclude_from: vec![],
            gitignore: false,
        };
        let plan = Plan::parse(&args).unwrap();
        let rules = Rules::load(&plan, &args.exclude, false).unwrap();
        let packet = rules.packet.clone();
        let payload = b"binary\0\xffdownload";
        let awcp = build_dir_awcp("result.bin", payload, true);
        let mid = awcp.len() / 2;

        // Happy path: chunk1, heartbeat, chunk2, final exit 0 -> publishes file.
        let transfer =
            Transfer::new(None, Some((plan.host.clone(), Some(rules))), None, true).unwrap();
        let expected_packet = packet.clone();
        let awcp_ok = awcp.clone();
        let code = run_download(
            "sid1",
            &test_admission(),
            &plan,
            true,
            Some(packet.clone()),
            transfer,
            move |req| {
                let expected_packet = expected_packet.clone();
                let awcp_ok = awcp_ok.clone();
                async move {
                    assert_eq!(req.uri().path(), "/api/v2/sessions/sid1/download");
                    let mut stream = req.into_body().into_data_stream();
                    let mut body = Vec::new();
                    while let Some(c) = stream.next().await {
                        body.extend_from_slice(&c.unwrap());
                    }
                    let hdr_len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
                    let hdr: Value = serde_json::from_slice(&body[4..4 + hdr_len]).unwrap();
                    assert_eq!(hdr["filtered"], true);
                    assert_eq!(&body[4 + hdr_len..], expected_packet.as_slice());

                    let mut resp = Vec::new();
                    resp.extend_from_slice(&frame(FRAME_STDOUT, 0, &awcp_ok[..mid]));
                    resp.extend_from_slice(&frame(FRAME_HEARTBEAT, mid as u64, &[]));
                    resp.extend_from_slice(&frame(FRAME_STDOUT, mid as u64, &awcp_ok[mid..]));
                    resp.extend_from_slice(&frame(
                        FRAME_FINAL,
                        awcp_ok.len() as u64,
                        &serde_json::to_vec(
                            &json!({ "operation_id": "op-1", "status": "exited", "exit_code": 0 }),
                        )
                        .unwrap(),
                    ));
                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_ENCODING, "identity")
                        .body(Body::from(resp))
                        .unwrap())
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(fs::read(dst.join("result.bin")).unwrap(), payload);

        // Error cases MUST NOT publish: missing final frame, nonzero exit, trailing bytes.
        for (name, extra_tail) in [
            ("missing_final", Vec::new()),
            (
                "nonzero_exit",
                frame(
                    FRAME_FINAL,
                    awcp.len() as u64,
                    &serde_json::to_vec(
                        &json!({ "operation_id": "op-1", "status": "exited", "exit_code": 7 }),
                    )
                    .unwrap(),
                ),
            ),
            (
                "trailing_bytes",
                [
                    frame(
                        FRAME_FINAL,
                        awcp.len() as u64,
                        &serde_json::to_vec(
                            &json!({ "operation_id": "op-1", "status": "exited", "exit_code": 0 }),
                        )
                        .unwrap(),
                    ),
                    vec![0u8],
                ]
                .concat(),
            ),
        ] {
            let bad_dst = dir.path().join(format!("bad-{name}"));
            let bad_args = CopyArgs {
                source: "farm:/work/out.bin".into(),
                destination: bad_dst.to_str().unwrap().into(),
                session_id: Some("sid1".into()),
                compress: true,
                exclude: vec![],
                exclude_from: vec![],
                gitignore: false,
            };
            let bad_plan = Plan::parse(&bad_args).unwrap();
            let transfer =
                Transfer::new(None, Some((bad_plan.host.clone(), None)), None, true).unwrap();
            let mut resp = frame(FRAME_STDOUT, 0, &awcp);
            resp.extend_from_slice(&extra_tail);
            let outcome = run_download(
                "sid1",
                &test_admission(),
                &bad_plan,
                true,
                None,
                transfer,
                move |_| {
                    let resp = resp.clone();
                    async move {
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_ENCODING, "identity")
                            .body(Body::from(resp))
                            .unwrap())
                    }
                },
            )
            .await;
            if name == "nonzero_exit" {
                assert_eq!(outcome.unwrap(), 7);
            } else {
                assert!(outcome.is_err(), "{name} should fail");
            }
            assert!(!bad_dst.exists(), "{name} must not publish destination");
        }
    }
}
