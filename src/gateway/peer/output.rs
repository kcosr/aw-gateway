//! Bounded in-memory command output tail with ordered binary framing.
//!
//! Producers never block on viewers. A single live follower pulls chunks on
//! demand from the ring; falling behind the retained tail ends that stream
//! with an explicit gap record so the caller can resume deliberately.
use axum::Json;
use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::watch;

const MAX_TAIL_BYTES: usize = 4 * 1024 * 1024;
const MAX_FRAME_PAYLOAD: usize = 64 * 1024;
// Bounds per-chunk metadata when alternating tiny writes across stdout/stderr
// cannot coalesce into the previous chunk (~256 KiB worst-case overhead).
const MAX_CHUNKS: usize = 4096;
const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_HEARTBEAT: u8 = 3;
const FRAME_FINAL: u8 = 4;
const FRAME_GAP: u8 = 5;
const FRAME_SNAPSHOT_END: u8 = 6;
const FRAME_HEADER_LEN: usize = 13;

#[derive(Clone)]
pub(super) struct Output {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    tail_cap: usize,
    max_chunks: usize,
    heartbeat: Duration,
}

struct State {
    chunks: VecDeque<Chunk>,
    retained_bytes: usize,
    end: u64,
    outcome: Option<Bytes>,
    cleared: bool,
    follower: bool,
    rev: u64,
}

struct Chunk {
    offset: u64,
    stderr: bool,
    data: Vec<u8>,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.offset + self.data.len() as u64
    }
}

impl State {
    fn base(&self) -> u64 {
        self.chunks.front().map_or(self.end, |chunk| chunk.offset)
    }

    fn bump(&mut self, changed: &watch::Sender<u64>) {
        self.rev = self.rev.wrapping_add(1);
        changed.send_replace(self.rev);
    }
}

fn lock(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn encode_frame(kind: u8, offset: u64, payload: &[u8]) -> Bytes {
    debug_assert!(payload.len() <= MAX_FRAME_PAYLOAD);
    let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    buf.push(kind);
    buf.extend_from_slice(&offset.to_be_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    Bytes::from(buf)
}

fn encode_json(value: &Value, fallback: &[u8]) -> Bytes {
    match serde_json::to_vec(value) {
        Ok(bytes) if bytes.len() <= MAX_FRAME_PAYLOAD => Bytes::from(bytes),
        _ => Bytes::copy_from_slice(fallback),
    }
}

fn json_error(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn append_bounded(target: &mut Vec<u8>, slice: &[u8]) {
    let needed = target.len() + slice.len();
    if target.capacity() < needed {
        let next = needed.next_power_of_two().min(MAX_FRAME_PAYLOAD);
        target.reserve_exact(next - target.len());
    }
    target.extend_from_slice(slice);
}

struct FollowerGuard {
    inner: Arc<Inner>,
    active: bool,
}

impl FollowerGuard {
    fn release(&mut self) {
        if self.active {
            self.active = false;
            lock(&self.inner.state).follower = false;
        }
    }
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        self.release();
    }
}

enum NextStep {
    Frame(Bytes),
    Terminal(Bytes),
    Wait,
    Close,
}

struct StreamState {
    guard: FollowerGuard,
    rx: watch::Receiver<u64>,
    cursor: u64,
    snapshot_end: Option<u64>,
    done: bool,
}

impl StreamState {
    fn poll_state(&mut self) -> NextStep {
        let state = lock(&self.guard.inner.state);
        if state.cleared {
            return NextStep::Close;
        }
        let base = state.base();
        if self.cursor < base {
            let gap = encode_json(
                &json!({ "error": "gap", "base": base, "end": state.end }),
                br#"{"error":"gap"}"#,
            );
            return NextStep::Terminal(encode_frame(FRAME_GAP, base, &gap));
        }

        let target = self.snapshot_end.unwrap_or(state.end);
        if self.cursor < target {
            let idx = state
                .chunks
                .partition_point(|chunk| chunk.end() <= self.cursor);
            if let Some(chunk) = state.chunks.get(idx) {
                let start = (self.cursor - chunk.offset) as usize;
                let stop = (target.min(chunk.end()) - chunk.offset) as usize;
                let slice = &chunk.data[start..stop];
                let kind = if chunk.stderr {
                    FRAME_STDERR
                } else {
                    FRAME_STDOUT
                };
                let frame = encode_frame(kind, self.cursor, slice);
                self.cursor += slice.len() as u64;
                return NextStep::Frame(frame);
            }
        }

        if let Some(outcome) = &state.outcome
            && self.snapshot_end.is_none_or(|limit| state.end == limit)
        {
            return NextStep::Terminal(encode_frame(FRAME_FINAL, state.end, outcome));
        }

        if let Some(limit) = self.snapshot_end {
            return NextStep::Terminal(encode_frame(FRAME_SNAPSHOT_END, limit, &[]));
        }

        NextStep::Wait
    }
}

async fn next_frame(mut stream: StreamState) -> Option<(Result<Bytes, Infallible>, StreamState)> {
    if stream.done {
        return None;
    }
    loop {
        // Observe the current revision before locking so no push/finish/clear
        // can land between unlocking and awaiting `rx.changed()`.
        let _ = stream.rx.borrow_and_update();
        match stream.poll_state() {
            NextStep::Frame(frame) => return Some((Ok(frame), stream)),
            NextStep::Terminal(frame) => {
                stream.done = true;
                stream.guard.release();
                return Some((Ok(frame), stream));
            }
            NextStep::Close => {
                stream.done = true;
                stream.guard.release();
                return None;
            }
            NextStep::Wait => {
                let heartbeat = stream.guard.inner.heartbeat;
                tokio::select! {
                    biased;
                    changed = stream.rx.changed() => {
                        if changed.is_err() {
                            stream.done = true;
                            stream.guard.release();
                            return None;
                        }
                    }
                    () = tokio::time::sleep(heartbeat) => {
                        if lock(&stream.guard.inner.state).cleared {
                            stream.done = true;
                            stream.guard.release();
                            return None;
                        }
                        let frame = encode_frame(FRAME_HEARTBEAT, stream.cursor, &[]);
                        return Some((Ok(frame), stream));
                    }
                }
            }
        }
    }
}

impl Output {
    pub(super) fn new() -> Self {
        Self::with_limits(MAX_TAIL_BYTES, MAX_CHUNKS, DEFAULT_HEARTBEAT)
    }

    fn with_limits(tail_cap: usize, max_chunks: usize, heartbeat: Duration) -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    chunks: VecDeque::new(),
                    retained_bytes: 0,
                    end: 0,
                    outcome: None,
                    cleared: false,
                    follower: false,
                    rev: 0,
                }),
                changed,
                tail_cap,
                max_chunks,
                heartbeat,
            }),
        }
    }

    pub(super) fn push(&self, stderr: bool, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = lock(&self.inner.state);
        if state.cleared || state.outcome.is_some() {
            return;
        }

        while !bytes.is_empty() {
            let take = if let Some(back) = state.chunks.back_mut()
                && back.stderr == stderr
                && back.data.len() < MAX_FRAME_PAYLOAD
            {
                let room = MAX_FRAME_PAYLOAD - back.data.len();
                let take = bytes.len().min(room);
                append_bounded(&mut back.data, &bytes[..take]);
                take
            } else {
                let take = bytes.len().min(MAX_FRAME_PAYLOAD);
                let offset = state.end;
                state.chunks.push_back(Chunk {
                    offset,
                    stderr,
                    data: bytes[..take].to_vec(),
                });
                take
            };
            state.end = state.end.saturating_add(take as u64);
            state.retained_bytes += take;
            bytes = &bytes[take..];

            while state.retained_bytes > self.inner.tail_cap
                || state.chunks.len() > self.inner.max_chunks
            {
                if let Some(evicted) = state.chunks.pop_front() {
                    state.retained_bytes -= evicted.data.len();
                } else {
                    break;
                }
            }
        }
        state.bump(&self.inner.changed);
    }

    pub(super) fn finish(&self, outcome: Value) {
        let encoded = encode_json(&outcome, br#"{"error":"outcome_too_large"}"#);
        let mut state = lock(&self.inner.state);
        if state.cleared || state.outcome.is_some() {
            return;
        }
        state.outcome = Some(encoded);
        state.bump(&self.inner.changed);
    }

    pub(super) fn clear(&self) {
        let mut state = lock(&self.inner.state);
        if state.cleared {
            return;
        }
        state.chunks = VecDeque::new();
        state.retained_bytes = 0;
        state.outcome = None;
        state.cleared = true;
        state.bump(&self.inner.changed);
    }

    pub(super) fn response(&self, after: u64, follow: bool) -> Response {
        let (rx, snapshot_end) = {
            let mut state = lock(&self.inner.state);
            if state.cleared {
                return json_error(StatusCode::GONE, json!({ "error": "unavailable" }));
            }
            if after > state.end {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "invalid_offset" }),
                );
            }
            if follow && state.follower {
                return json_error(StatusCode::CONFLICT, json!({ "error": "occupied" }));
            }
            let base = state.base();
            if after < base {
                return json_error(
                    StatusCode::GONE,
                    json!({ "error": "gap", "base": base, "end": state.end }),
                );
            }
            if follow {
                state.follower = true;
            }
            let snapshot_end = (!follow).then_some(state.end);
            (self.inner.changed.subscribe(), snapshot_end)
        };

        let guard = FollowerGuard {
            inner: Arc::clone(&self.inner),
            active: follow,
        };
        let body = Body::from_stream(stream::unfold(
            StreamState {
                guard,
                rx,
                cursor: after,
                snapshot_end,
                done: false,
            },
            next_frame,
        ));

        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_ENCODING, "identity")
            .header(header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[derive(Debug, PartialEq, Eq)]
    struct Frame {
        kind: u8,
        offset: u64,
        payload: Vec<u8>,
    }

    async fn read_body(response: Response) -> Vec<u8> {
        let mut body = response.into_body().into_data_stream();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk.expect("stream chunk"));
        }
        out
    }

    fn decode_frames(mut bytes: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        while !bytes.is_empty() {
            assert!(bytes.len() >= FRAME_HEADER_LEN, "truncated frame header");
            let kind = bytes[0];
            let offset = u64::from_be_bytes(bytes[1..9].try_into().unwrap());
            let len = u32::from_be_bytes(bytes[9..13].try_into().unwrap()) as usize;
            assert!(len <= MAX_FRAME_PAYLOAD, "frame exceeds 64 KiB cap");
            bytes = &bytes[FRAME_HEADER_LEN..];
            assert!(bytes.len() >= len, "truncated frame payload");
            frames.push(Frame {
                kind,
                offset,
                payload: bytes[..len].to_vec(),
            });
            bytes = &bytes[len..];
        }
        frames
    }

    async fn read_json(response: Response) -> Value {
        serde_json::from_slice(&read_body(response).await).expect("json error body")
    }

    #[tokio::test]
    async fn ordered_streams_snapshot_and_follow_resume() {
        let output = Output::new();
        output.push(false, b"head\0\xff");
        output.push(true, b"err1");

        let snap = output.response(0, false);
        assert_eq!(snap.status(), StatusCode::OK);
        assert_eq!(
            snap.headers().get(header::CONTENT_ENCODING).unwrap(),
            "identity"
        );
        let frames = decode_frames(&read_body(snap).await);
        assert_eq!(
            frames,
            vec![
                Frame {
                    kind: FRAME_STDOUT,
                    offset: 0,
                    payload: b"head\0\xff".to_vec(),
                },
                Frame {
                    kind: FRAME_STDERR,
                    offset: 6,
                    payload: b"err1".to_vec(),
                },
                Frame {
                    kind: FRAME_SNAPSHOT_END,
                    offset: 10,
                    payload: Vec::new(),
                },
            ]
        );

        let live = output.response(10, true);
        assert_eq!(live.status(), StatusCode::OK);
        let writer = output.clone();
        let producer = tokio::spawn(async move {
            tokio::task::yield_now().await;
            writer.push(false, b"tail");
            writer.finish(json!({ "status": "exited", "exit_code": 0 }));
        });
        let frames = decode_frames(&read_body(live).await);
        producer.await.unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[0],
            Frame {
                kind: FRAME_STDOUT,
                offset: 10,
                payload: b"tail".to_vec(),
            }
        );
        assert_eq!(frames[1].kind, FRAME_FINAL);
        assert_eq!(frames[1].offset, 14);
        assert_eq!(
            serde_json::from_slice::<Value>(&frames[1].payload).unwrap(),
            json!({ "status": "exited", "exit_code": 0 })
        );
    }

    #[tokio::test]
    async fn single_follower_is_atomic_and_releases_on_drop() {
        let output = Output::new();
        output.push(false, b"abc");

        let first = output.response(0, true);
        assert_eq!(first.status(), StatusCode::OK);

        let second = output.response(0, true);
        assert_eq!(second.status(), StatusCode::CONFLICT);
        assert_eq!(read_json(second).await, json!({ "error": "occupied" }));

        let snapshot = output.response(0, false);
        assert_eq!(snapshot.status(), StatusCode::OK);
        drop(snapshot);

        drop(first);

        let third = output.response(0, true);
        assert_eq!(third.status(), StatusCode::OK);
        output.finish(json!({ "status": "exited", "exit_code": 0 }));
        let frames = decode_frames(&read_body(third).await);
        assert_eq!(frames.last().unwrap().kind, FRAME_FINAL);

        // Follower slot is free immediately once the terminal frame is yielded.
        let fourth = output.response(3, true);
        assert_eq!(fourth.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_offset_and_410_gap_and_live_gap_frame() {
        let output = Output::with_limits(128, 32, Duration::from_secs(60));
        output.push(false, &[b'a'; 64]);

        let ahead = output.response(65, false);
        assert_eq!(ahead.status(), StatusCode::BAD_REQUEST);

        // Attach a slow live follower at offset 0 and flood past the cap before it reads.
        let slow = output.response(0, true);
        assert_eq!(slow.status(), StatusCode::OK);
        output.push(false, &[b'b'; 64]);
        output.push(true, &[b'c'; 64]);
        output.push(false, &[b'd'; 64]);

        let frames = decode_frames(&read_body(slow).await);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, FRAME_GAP);
        let gap: Value = serde_json::from_slice(&frames[0].payload).unwrap();
        let base = gap["base"].as_u64().unwrap();
        let end = gap["end"].as_u64().unwrap();
        assert_eq!(gap, json!({ "error": "gap", "base": base, "end": end }));
        assert_eq!(frames[0].offset, base);
        assert!(base > 0 && end == 256);

        // Requesting before base returns 410 gap JSON.
        let stale = output.response(0, true);
        assert_eq!(stale.status(), StatusCode::GONE);
        assert_eq!(
            read_json(stale).await,
            json!({ "error": "gap", "base": base, "end": end })
        );

        // Resuming at base delivers the exact retained suffix.
        output.finish(json!({ "status": "exited", "exit_code": 2 }));
        let resumed = output.response(base, true);
        assert_eq!(resumed.status(), StatusCode::OK);
        let frames = decode_frames(&read_body(resumed).await);
        assert_eq!(frames.last().unwrap().kind, FRAME_FINAL);
        let mut cursor = base;
        for frame in &frames[..frames.len() - 1] {
            assert_eq!(frame.offset, cursor);
            cursor += frame.payload.len() as u64;
        }
        assert_eq!(cursor, end);
    }

    #[tokio::test]
    async fn tail_cap_and_tiny_write_overhead_stay_bounded() {
        let output = Output::new();
        // Exact 4 MiB in 64 KiB writes stays intact.
        let block = vec![b'x'; MAX_FRAME_PAYLOAD];
        for _ in 0..64 {
            output.push(false, &block);
        }
        {
            let state = lock(&output.inner.state);
            assert_eq!(state.base(), 0);
            assert_eq!(state.end, MAX_TAIL_BYTES as u64);
            assert_eq!(state.chunks.len(), 64);
        }

        // One more byte evicts the oldest chunk so retained bytes stay <= 4 MiB.
        output.push(false, b"y");
        {
            let state = lock(&output.inner.state);
            assert!(state.base() > 0);
            assert!(state.retained_bytes <= MAX_TAIL_BYTES);
        }

        // Many tiny same-stream writes coalesce into <= 64 KiB chunks.
        let coalesced = Output::new();
        for _ in 0..10_000 {
            coalesced.push(false, b"z");
        }
        {
            let state = lock(&coalesced.inner.state);
            assert_eq!(state.end, 10_000);
            assert_eq!(state.chunks.len(), 1);
            assert!(state.chunks[0].data.capacity() <= MAX_FRAME_PAYLOAD);
        }
        // Reconnect at a coalesced interior byte offset still works seamlessly.
        let snap = coalesced.response(2500, false);
        assert_eq!(snap.status(), StatusCode::OK);
        let frames = decode_frames(&read_body(snap).await);
        assert_eq!(frames[0].offset, 2500);
        assert_eq!(frames[0].payload.len(), 7500);
        assert_eq!(frames[1].kind, FRAME_SNAPSHOT_END);
        assert_eq!(frames[1].offset, 10_000);

        // Alternating 1-byte stdout/stderr writes cannot coalesce but stay capped by MAX_CHUNKS.
        let alternating = Output::new();
        for i in 0..(MAX_CHUNKS + 500) {
            alternating.push(i % 2 == 1, b"a");
        }
        let state = lock(&alternating.inner.state);
        assert_eq!(state.chunks.len(), MAX_CHUNKS);
        assert_eq!(state.base(), 500);
        assert_eq!(state.end, (MAX_CHUNKS + 500) as u64);
    }

    #[tokio::test]
    async fn quiet_follower_receives_heartbeats_without_advancing_cursor() {
        let output = Output::with_limits(4096, 64, Duration::from_millis(20));
        output.push(false, b"hi");

        let response = output.response(0, true);
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();

        let first = decode_frames(&body.next().await.unwrap().unwrap());
        assert_eq!(
            first,
            vec![Frame {
                kind: FRAME_STDOUT,
                offset: 0,
                payload: b"hi".to_vec(),
            }]
        );

        let hb = decode_frames(&body.next().await.unwrap().unwrap());
        assert_eq!(
            hb,
            vec![Frame {
                kind: FRAME_HEARTBEAT,
                offset: 2,
                payload: Vec::new(),
            }]
        );

        output.push(true, b"!");
        output.finish(json!({ "status": "exited", "exit_code": 0 }));

        let mut rest = Vec::new();
        while let Some(chunk) = body.next().await {
            rest.extend_from_slice(&chunk.unwrap());
        }
        let tail = decode_frames(&rest);
        assert_eq!(tail[0].kind, FRAME_STDERR);
        assert_eq!(tail[0].offset, 2);
        assert_eq!(tail[0].payload, b"!");
        assert_eq!(tail[1].kind, FRAME_FINAL);
        assert_eq!(tail[1].offset, 3);
    }

    #[tokio::test]
    async fn clear_drops_bytes_closes_running_viewer_and_returns_unavailable() {
        let output = Output::new();
        output.push(false, b"secret-output");

        let live = output.response(0, true);
        assert_eq!(live.status(), StatusCode::OK);
        let mut body = live.into_body().into_data_stream();
        let first = decode_frames(&body.next().await.unwrap().unwrap());
        assert_eq!(first[0].payload, b"secret-output");

        output.clear();
        {
            let state = lock(&output.inner.state);
            assert!(state.chunks.is_empty());
            assert_eq!(state.retained_bytes, 0);
        }

        // Running viewer closes immediately without emitting a final outcome.
        assert!(body.next().await.is_none());

        // Late pushes and finish do not resurrect cleared state.
        output.push(false, b"late");
        output.finish(json!({ "status": "exited", "exit_code": 0 }));

        let after = output.response(0, true);
        assert_eq!(after.status(), StatusCode::GONE);
        assert_eq!(read_json(after).await, json!({ "error": "unavailable" }));
    }
}
