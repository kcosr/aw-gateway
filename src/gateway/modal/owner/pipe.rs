//! Bind exactly one local pipe to one hosted exec. Keep provider stdin and
//! each output descriptor independent. Tag 0 carries a heartbeat from
//! Gateway to the guest watchdog. It never comes from the controller.
use super::super::{Record, Session, Streams, bridge, refused};
use crate::agent_control::StreamProfile;
use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{
    UnixStream,
    unix::{ReadHalf, WriteHalf, pipe},
};
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

const IO_LIMIT: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(4);

pub(super) async fn run(
    session: &mut Session<'_>,
    record: &mut Record,
    profile: &StreamProfile,
    mut client: UnixStream,
    instance: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let (input, read) = pipe::pipe()?;
    let (out, stdout) = pipe::pipe()?;
    let (err, stderr) = pipe::pipe()?;
    let stop = cancel.child_token();
    let streams = Streams {
        stdin: Some(read.into_blocking_fd()?.into()),
        stdout: Some(out.into_blocking_fd()?.into()),
        stderr: Some(err.into_blocking_fd()?.into()),
        cancel: stop.clone(),
        sender_failed: None,
    };
    let sandbox_id = record.sandbox_id.clone().context("missing Modal sandbox")?;
    // Only the reviewed, static profile goes in argv. Worker input always
    // travels over the dedicated binary channel.
    let argv = vec![
        "/usr/bin/python3".into(),
        "-I".into(),
        "-u".into(),
        "-c".into(),
        include_str!("../worker.py").into(),
        json!({"argv":profile.argv,"env":profile.env}).to_string(),
    ];
    let job = bridge::Command {
        sandbox_id: &sandbox_id,
        argv: &argv,
        cwd: &profile.cwd,
        env: &Default::default(),
    };
    session.operation_id = crate::random::random_hex(16)?;
    {
        let command = session.command(record, job, streams, None);
        let (rx, tx) = client.split();
        let relay = relay(instance, rx, tx, input, stdout, stderr);
        tokio::pin!(command, relay);
        // Cancellation is cooperative. Always drain the SDK helper and its
        // journal updates before the owner starts retiring the sandbox.
        let code = tokio::select! {
            result = &mut command => {
                let code = result?;
                ensure!(code == 0, refused("worker_failed"));
                timeout(IO_LIMIT, relay).await??;
                code
            }
            result = &mut relay => {
                if let Err(e) = result {
                    stop.cancel();
                    let _ = command.await;
                    return Err(e);
                }
                command.await?
            }
        };
        ensure!(code == 0 && !stop.is_cancelled(), refused("worker_failed"));
    }
    frame(
        &mut client,
        3,
        br#"{"code":0,"signal":null,"cancelled":false}"#,
    )
    .await?;
    Ok(())
}

async fn relay(
    instance: &str,
    mut rx: ReadHalf<'_>,
    tx: WriteHalf<'_>,
    input: pipe::Sender,
    stdout: pipe::Receiver,
    stderr: pipe::Receiver,
) -> Result<()> {
    let output = output(instance, tx, stdout, stderr);
    tokio::pin!(output);
    tokio::select! {
        result = &mut output => {
            result?;
            Err(refused("premature_exit"))
        }
        result = forward(&mut rx, input) => {
            result?;
            tokio::select! {
                result = &mut output => result,
                _ = rx.read_u8() => Err(refused("owner_disconnected")),
            }
        }
    }
}

async fn forward(rx: &mut ReadHalf<'_>, mut input: pipe::Sender) -> Result<()> {
    let mut bytes = vec![0u8; 65536];
    loop {
        let tag = match timeout(HEARTBEAT, rx.read_u8()).await {
            Ok(tag) => tag?,
            Err(_) => {
                timeout(IO_LIMIT, input.write_all(&[0; 5])).await??;
                continue;
            }
        };
        if tag == 4 {
            return Err(refused("cancelled"));
        }
        let len = timeout(IO_LIMIT, rx.read_u32()).await??;
        ensure!(
            matches!((tag, len), (1, 1..=65536) | (3, 0)),
            refused("invalid_frame")
        );
        let data = &mut bytes[..len as usize];
        timeout(IO_LIMIT, rx.read_exact(data)).await??;
        frame(&mut input, tag, data).await?;
        if tag == 3 {
            return Ok(());
        }
    }
}

async fn frame<W: AsyncWriteExt + Unpin>(tx: &mut W, tag: u8, bytes: &[u8]) -> Result<()> {
    timeout(IO_LIMIT, async {
        tx.write_u8(tag).await?;
        tx.write_u32(bytes.len() as u32).await?;
        tx.write_all(bytes).await
    })
    .await??;
    Ok(())
}

async fn output(
    instance: &str,
    mut tx: WriteHalf<'_>,
    mut stdout: pipe::Receiver,
    mut stderr: pipe::Receiver,
) -> Result<()> {
    let pid = timeout(Duration::from_secs(30), async {
        let mut line = Vec::new();
        loop {
            let b = stdout.read_u8().await?;
            if b == b'\n' {
                break;
            }
            ensure!(
                line.len() < 10 && b.is_ascii_digit(),
                refused("invalid_worker")
            );
            line.push(b);
        }
        let pid = std::str::from_utf8(&line)?.parse::<u32>()?;
        ensure!(pid > 1, refused("invalid_worker"));
        Ok::<_, anyhow::Error>(pid)
    })
    .await??;
    let response = json!({"instance":instance, "pid":pid});
    timeout(IO_LIMIT, tx.write_all(format!("{response}\n").as_bytes())).await??;
    let mut out = vec![0u8; 32768];
    let mut err = vec![0u8; 32768];
    let (mut open_out, mut open_err) = (true, true);
    while open_out || open_err {
        tokio::select! {
            n = stdout.read(&mut out), if open_out => {
                let n = n?;
                open_out = n != 0;
                if open_out { frame(&mut tx, 1, &out[..n]).await?; }
            }
            n = stderr.read(&mut err), if open_err => {
                let n = n?;
                open_err = n != 0;
                if open_err { frame(&mut tx, 2, &err[..n]).await?; }
            }
        }
    }
    Ok(())
}
