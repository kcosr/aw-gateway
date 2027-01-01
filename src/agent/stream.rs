//! A single child over one owner stream. No framing, buffering or scheduling
//! state is shared with another child.
use super::super::{ControlRequestId, ControlSuccess, write_control_response_ref};
use super::Children;
use crate::agent::state::SocketOwner;
use crate::agent_control::{StreamParams, StreamProfile};
use anyhow::{Context, bail, ensure};
use serde_json::json;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, unix::AsyncFd};
use tokio::net::{
    UnixStream,
    unix::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, Semaphore, SemaphorePermit, mpsc};
use tokio::time::{Duration, sleep, timeout};

type Master = AsyncFd<File>;
type Writer = Mutex<OwnedWriteHalf>;
const DEADLINE: Duration = Duration::from_secs(3);
const OUTPUT_DEADLINE: Duration = Duration::from_secs(30);
const MAX_INPUT: usize = 64 * 1024;
const MAX_OUTPUT: usize = 32 * 1024;
const PTY_INPUT_BYTES: usize = 1024 * 1024;
const PTY_INPUT_FRAMES: usize = 4096;

fn checked(n: i32) -> io::Result<i32> {
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n)
    }
}

fn size(m: &Master, [cols, rows]: [u16; 2]) -> anyhow::Result<()> {
    ensure!((2..=240).contains(&cols) && (1..=80).contains(&rows));
    let win = libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: m and the winsize remain valid for the duration of the ioctl.
    checked(unsafe { libc::ioctl(m.as_raw_fd(), libc::TIOCSWINSZ, &win) })?;
    Ok(())
}

fn terminal(c: &mut Command, dimensions: [u16; 2], who: SocketOwner) -> anyhow::Result<Master> {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    // The two ends are close-on-exec from creation, including during concurrent starts.
    // SAFETY: a successful posix_openpt gives us exclusive ownership of a new descriptor.
    let m = unsafe {
        std::fs::File::from_raw_fd(checked(libc::posix_openpt(flags | libc::O_NONBLOCK))?)
    };
    let fd = m.as_raw_fd();
    let mut index: libc::c_uint = 0;
    // SAFETY: fd remains open, index is valid writable storage.
    unsafe {
        checked(libc::grantpt(fd))?;
        checked(libc::unlockpt(fd))?;
        checked(libc::ioctl(fd, libc::TIOCGPTN, &mut index))?;
    }
    // Atomically close-on-exec even if a different session starts concurrently.
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NOFOLLOW)
        .open(format!("/dev/pts/{index}"))?;
    // SAFETY: slave owns a live descriptor.
    ensure!(
        checked(unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFD) })? & libc::FD_CLOEXEC != 0
    );
    checked(unsafe { libc::fchown(slave.as_raw_fd(), who.uid, who.gid) })?;
    c.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: AsyncFd exclusively owns this File and its stable descriptor until drop.
    let m = unsafe { AsyncFd::register(m) }?;
    size(&m, dimensions)?;
    Ok(m)
}

async fn frame(w: &Writer, tag: u8, bytes: &[u8]) -> anyhow::Result<()> {
    let mut w = w.lock().await;
    let mut buf = Vec::with_capacity(bytes.len() + 5);
    buf.push(tag);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    w.write_all(&buf).await?;
    Ok(())
}

async fn pump(w: &Writer, mut pipe: impl AsyncRead + Unpin, tag: u8) -> anyhow::Result<()> {
    let mut buf = vec![0; MAX_OUTPUT];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        timeout(OUTPUT_DEADLINE, frame(w, tag, &buf[..n])).await??;
    }
}

async fn pty_output(w: &Writer, m: &Master, exit: &Notify) -> anyhow::Result<()> {
    let mut buf = vec![0; MAX_OUTPUT];
    let mut drain = None;
    loop {
        let result = if drain.is_some() {
            m.get_ref().read(&mut buf)
        } else {
            let mut ready = tokio::select! {
                biased;
                _ = exit.notified() => {
                    // A disowned job in another session may retain the slave.
                    // Flush what is queued, never wait for that job or follow
                    // a writer that continues producing after the shell exits.
                    drain = Some(256 * 1024usize);
                    continue;
                }
                ready = m.readable() => ready?,
            };
            match ready.try_io(|m| m.get_ref().read(&mut buf)) {
                Ok(read) => read,
                Err(_) => continue,
            }
        };
        match result {
            Ok(0) => return Ok(()),
            Ok(n) => {
                frame(w, 1, &buf[..n]).await?;
                if let Some(left) = &mut drain {
                    *left = left.saturating_sub(n);
                    if *left == 0 {
                        return Ok(());
                    }
                }
            }
            Err(e)
                if e.raw_os_error() == Some(libc::EIO) || e.kind() == io::ErrorKind::WouldBlock =>
            {
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn pty_input(m: &Master, mut data: &[u8]) -> anyhow::Result<()> {
    while !data.is_empty() {
        let mut ready = m.writable().await?;
        if let Ok(n) = ready.try_io(|m| m.get_ref().write(data)) {
            let n = n?;
            ensure!(n > 0);
            data = &data[n..];
        }
    }
    Ok(())
}

enum Input {
    Data(Vec<u8>),
    Resize([u16; 2]),
    Eof,
}

async fn read_input<'a>(
    socket: &mut OwnedReadHalf,
    terminal: Option<&'a Semaphore>,
    queue: mpsc::Sender<(Input, Option<SemaphorePermit<'a>>)>,
) -> anyhow::Result<()> {
    let tty = terminal.is_some();
    let mut ended = false;
    loop {
        let kind = socket.read_u8().await?;
        let n = socket.read_u32().await? as usize;
        let message = match (kind, n) {
            (1, 1..=MAX_INPUT) if !ended => {
                let mut data = vec![0; n];
                socket.read_exact(&mut data).await?;
                Input::Data(data)
            }
            (2, 4) if tty => Input::Resize([socket.read_u16().await?, socket.read_u16().await?]),
            (3, 0) if !tty && !ended => {
                ended = true;
                Input::Eof
            }
            (4, 0) => return Ok(()),
            _ => bail!("invalid stream input"),
        };
        if let Some(budget) = terminal {
            // Never wait for space in front of an in-band cancel. If a caller
            // exceeds either bound, cancel this PTY instead of dropping keys.
            let Ok(bytes) = budget.try_acquire_many(n as u32) else {
                return Ok(());
            };
            if queue.try_send((message, Some(bytes))).is_err() {
                return Ok(());
            }
            continue;
        }
        // A blocked stdin may backpressure this client, but a lost caller
        // must still be noticed even while there is unread data in the socket.
        loop {
            tokio::select! {
                permit = queue.reserve() => {
                    permit?.send((message, None));
                    break;
                }
                _ = sleep(Duration::from_millis(250)) => {
                    let mut fd = libc::pollfd {fd: socket.as_ref().as_raw_fd(), events: libc::POLLRDHUP, revents: 0};
                    // SAFETY: the socket and single pollfd are live for this nonblocking check.
                    ensure!(unsafe { libc::poll(&mut fd, 1, 0) } == 0, "stream disconnected");
                }
            }
        }
    }
}

// Linux reports EIO if a final keystroke or resize races the slave closing.
// The session leader and output drain still supply its real exit status.
fn terminal_input(result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.raw_os_error() == Some(libc::EIO)) =>
        {
            Ok(())
        }
        other => other,
    }
}

async fn input(
    socket: &mut OwnedReadHalf,
    master: Option<&Master>,
    mut pipe: Option<ChildStdin>,
    eof: &AtomicBool,
) -> anyhow::Result<()> {
    // A cancel bypasses queued input. Resize and data retain wire order.
    let budget = master.map(|_| Semaphore::new(PTY_INPUT_BYTES));
    let (send, mut receive) = mpsc::channel(if master.is_some() {
        PTY_INPUT_FRAMES
    } else {
        16
    });
    let read = read_input(socket, budget.as_ref(), send);
    let write = async {
        while let Some((message, _bytes)) = receive.recv().await {
            match message {
                Input::Data(bytes) => {
                    if let Some(m) = master {
                        terminal_input(pty_input(m, &bytes).await)?;
                    } else {
                        pipe.as_mut()
                            .context("stdin closed")?
                            .write_all(&bytes)
                            .await?;
                    }
                }
                Input::Resize(dimensions) => {
                    terminal_input(size(master.context("not a terminal")?, dimensions))?
                }
                Input::Eof => {
                    eof.store(true, Ordering::SeqCst);
                    drop(pipe.take());
                }
            }
        }
        bail!("input ended")
    };
    tokio::select! {
        result = read => result,
        result = write => result,
    }
}

// Hold an open directory through fork. Resolve each component relative to
// that descriptor to prevent a symlink swap in a user-controlled subdirectory.
fn directory(path: &Path) -> anyhow::Result<File> {
    ensure!(path.is_absolute());
    let mut dir = File::open("/")?;
    for component in path.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(value) => CString::new(value.as_encoded_bytes())?,
            _ => bail!("invalid working directory"),
        };
        let flags = libc::O_DIRECTORY | libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: name is NUL terminated. A successful openat returns a new fd.
        dir = unsafe {
            File::from_raw_fd(checked(libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags,
            ))?)
        };
    }
    Ok(dir)
}

fn command(
    who: SocketOwner,
    spec: &StreamProfile,
    params: &StreamParams,
) -> anyhow::Result<(Command, Option<Master>)> {
    let cwd = directory(Path::new(params.cwd.as_deref().unwrap_or(&spec.cwd)))?;
    let mut cmd = Command::from(crate::process_security::child_command(&spec.argv[0], 0));
    cmd.args(&spec.argv[1..])
        .env_clear()
        .envs(&spec.env)
        .envs(&params.env)
        .kill_on_drop(true);
    let master = if let Some(dim) = params.size {
        Some(terminal(&mut cmd, dim, who)?)
    } else {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        None
    };
    let tty = spec.pty;
    // SAFETY: only async-signal-safe syscalls after fork. The working directory
    // remains open until exec and the descriptor is close-on-exec.
    unsafe {
        cmd.pre_exec(move || {
            checked(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
            crate::unix_priv::drop_to_user_pre_exec(who.uid, who.gid, &[])?;
            checked(libc::fchdir(cwd.as_raw_fd()))?;
            checked(libc::setsid())?;
            if tty {
                checked(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
            }
            Ok(())
        });
    }
    Ok((cmd, master))
}

pub(super) async fn refuse(
    mut socket: UnixStream,
    id: ControlRequestId,
    instance: &str,
) -> anyhow::Result<()> {
    let reply = ControlSuccess::new(id, json!({"instance":instance,"refused":true}));
    timeout(DEADLINE, write_control_response_ref(&mut socket, reply)).await?
}

// Tokio can also fail while registering an already spawned child. Only
// definite Linux fork / exec failures count as a pre-launch refusal.
fn spawn_refused(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error),
        Some(libc::EAGAIN | libc::ENOENT | libc::EACCES | libc::ENOEXEC | libc::ETXTBSY)
    )
}

pub(super) async fn serve(
    mut socket: UnixStream,
    id: ControlRequestId,
    who: SocketOwner,
    children: &Children,
    spec: &StreamProfile,
    params: StreamParams,
    slot: &mut Option<SemaphorePermit<'_>>,
) -> anyhow::Result<()> {
    let (cmd, master) = match command(who, spec, &params) {
        Err(_) if spec.pty => return refuse(socket, id, &params.instance).await,
        other => other?,
    };
    let (mut child, registration) = match children.spawn(cmd) {
        Err(error) if spec.pty && spawn_refused(&error) => {
            return refuse(socket, id, &params.instance).await;
        }
        other => other?,
    };
    let pid = registration.pid;
    let reply = ControlSuccess::new(id, json!({"pid":pid,"instance":params.instance}));
    drop(params);
    let result = async {
        timeout(DEADLINE, write_control_response_ref(&mut socket, reply)).await??;
        run(socket, &mut child, pid, master, who.uid, slot).await
    }
    .await;
    if result.is_err() && spec.pty && slot.is_some() {
        if child.id().is_some() {
            terminate(&mut child, pid).await?;
        }
        end_terminal_session(pid, who.uid);
    }
    result
}

async fn run(
    socket: UnixStream,
    child: &mut Child,
    pid: i32,
    master: Option<Master>,
    uid: u32,
    slot: &mut Option<SemaphorePermit<'_>>,
) -> anyhow::Result<()> {
    let (mut reader, writer) = socket.into_split();
    let writer = Mutex::new(writer);
    let exit = {
        let master = master.as_ref();
        let eof = AtomicBool::new(false);
        let exited = Notify::new();
        let rx = input(&mut reader, master, child.stdin.take(), &eof);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let tx = async {
            if let Some(m) = master {
                pty_output(&writer, m, &exited).await
            } else {
                tokio::try_join!(
                    pump(&writer, stdout.context("missing stdout")?, 1),
                    pump(&writer, stderr.context("missing stderr")?, 2)
                )?;
                Ok(())
            }
        };
        tokio::pin!(rx, tx);
        let mut drained = false;
        let mut cancelled = false;
        let status = loop {
            tokio::select! {
                biased;
                result = child.wait() => break result?,
                result = &mut rx => {
                    result?;
                    cancelled = true;
                    break terminate(child, pid).await?;
                }
                result = &mut tx, if !drained => {
                    result?;
                    drained = true;
                }
            }
        };
        if master.is_some() {
            end_terminal_session(pid, uid);
            exited.notify_one();
        } else {
            ensure!(
                status.success() && eof.load(Ordering::SeqCst) && !cancelled,
                "required process lost"
            );
        }
        if !drained {
            let drain = if cancelled { DEADLINE } else { OUTPUT_DEADLINE };
            timeout(drain, &mut tx).await??;
        }
        json!({"code":status.code(),"signal":status.signal(),"cancelled":cancelled})
    };
    let tty = master.is_some();
    drop(master);
    // The next turn can arrive as soon as this frame leaves the socket.
    drop(slot.take());
    timeout(
        OUTPUT_DEADLINE,
        frame(&writer, 3, &serde_json::to_vec(&exit)?),
    )
    .await??;
    if tty {
        // Keep our read half alive until the host has seen the exit and EOF.
        // Otherwise a crossing key can reset the socket and lose the exit.
        writer.into_inner().shutdown().await?;
        let _ = timeout(
            Duration::from_secs(1),
            tokio::io::copy(&mut reader, &mut tokio::io::sink()),
        )
        .await;
    }
    Ok(())
}

fn end_terminal_session(sid: i32, uid: u32) {
    // Include background process groups but never cross sessions. Use the
    // same process/start-time recheck as the agent's existing idle reaper.
    use crate::agent::process::{read_process_table, signal_matching_processes};
    let jobs: Vec<_> = read_process_table(Path::new("/proc"))
        .iter()
        .filter(|proc| {
            proc.pid > 1
                && proc.uid == uid
                && proc.start_time.is_some()
                && unsafe { libc::getsid(proc.pid as i32) } == sid
        })
        .map(Into::into)
        .collect();
    signal_matching_processes(&jobs, libc::SIGKILL);
}

async fn terminate(
    child: &mut tokio::process::Child,
    pid: i32,
) -> anyhow::Result<std::process::ExitStatus> {
    // Only signal the session leader's group while its PID is owned and unreaped.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    child.start_kill()?;
    Ok(timeout(DEADLINE, child.wait()).await??)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::task::JoinHandle;

    // Exercise the same descriptor ownership, framing and supervision as PID 1
    // without requiring account-changing privileges in the test process.
    fn session(script: &str, tty: bool) -> (UnixStream, JoinHandle<anyhow::Result<()>>) {
        let (host, guest) = UnixStream::pair().unwrap();
        let mut cmd = Command::from(crate::process_security::child_command("/bin/sh", 0));
        cmd.args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .kill_on_drop(true);
        let who = SocketOwner {
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
        };
        let master = if tty {
            Some(terminal(&mut cmd, [80, 24], who).unwrap())
        } else {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            None
        };
        // SAFETY: setsid and ioctl are raw syscalls after fork.
        unsafe {
            cmd.pre_exec(move || {
                checked(libc::setsid())?;
                if tty {
                    checked(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        let result = tokio::spawn(async move {
            let slots = tokio::sync::Semaphore::new(1);
            let mut slot = Some(slots.try_acquire().unwrap());
            run(guest, &mut child, pid, master, who.uid, &mut slot).await
        });
        (host, result)
    }

    async fn send(host: &mut UnixStream, tag: u8, payload: &[u8]) {
        host.write_u8(tag).await.unwrap();
        host.write_u32(payload.len() as u32).await.unwrap();
        host.write_all(payload).await.unwrap();
    }

    async fn read(host: &mut UnixStream) -> (u8, Vec<u8>) {
        let tag = timeout(Duration::from_secs(8), host.read_u8())
            .await
            .unwrap()
            .unwrap();
        let len = host.read_u32().await.unwrap() as usize;
        assert!(len <= MAX_OUTPUT);
        let mut bytes = vec![0; len];
        host.read_exact(&mut bytes).await.unwrap();
        (tag, bytes)
    }

    #[test]
    fn only_definite_fork_or_exec_failures_allow_terminal_refusal() {
        assert!(spawn_refused(
            &io::Error::from_raw_os_error(libc::EAGAIN).into()
        ));
        assert!(!spawn_refused(
            &io::Error::from_raw_os_error(libc::ENOMEM).into()
        ));
        assert!(!spawn_refused(&anyhow::anyhow!("missing child PID")));
    }

    #[tokio::test]
    async fn worker_stream_preserves_bytes_and_separates_stderr_then_confirms_eof() {
        let (mut host, done) = session("cat; printf diagnostic >&2", false);
        let bytes: Vec<u8> = (0..=255u8).cycle().take(MAX_INPUT).collect();
        send(&mut host, 1, &bytes).await;
        send(&mut host, 3, &[]).await;
        let (mut out, mut err) = (vec![], vec![]);
        loop {
            let (tag, data) = read(&mut host).await;
            match tag {
                1 => out.extend(data),
                2 => err.extend(data),
                3 => {
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
                        json!({"code":0,"signal":null,"cancelled":false})
                    );
                    break;
                }
                _ => panic!("unexpected frame"),
            }
        }
        assert_eq!(out, bytes);
        assert_eq!(err, b"diagnostic");
        done.await.unwrap().unwrap();
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn worker_requires_both_success_and_explicit_eof() {
        let (host, result) = session("exit 0", false);
        assert!(result.await.unwrap().is_err());
        drop(host);
        let (mut host, result) = session("cat; exit 7", false);
        send(&mut host, 3, &[]).await;
        assert!(result.await.unwrap().is_err());
        let (host, result) = session("cat", false);
        drop(host);
        assert!(result.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn two_terminals_keep_their_own_dimensions_and_exit_status() {
        let program = "read -r line; stty size; exit 7";
        let (mut a, a_done) = session(program, true);
        let (mut b, b_done) = session(program, true);
        send(&mut a, 2, &[0, 125, 0, 44]).await;
        for (host, expected) in [(&mut a, "44 125"), (&mut b, "24 80")] {
            send(host, 1, b"go\r").await;
            let mut output = vec![];
            loop {
                let (tag, data) = read(host).await;
                if tag == 3 {
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
                        json!({"code":7,"signal":null,"cancelled":false})
                    );
                    break;
                }
                assert_eq!(tag, 1);
                output.extend(data);
            }
            assert!(String::from_utf8(output).unwrap().contains(expected));
        }
        drop((a, b));
        a_done.await.unwrap().unwrap();
        b_done.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancel_bypasses_blocked_terminal_stdin() {
        let (mut host, done) = session("stty raw -echo; printf ready; exec sleep 30", true);
        assert_eq!(read(&mut host).await, (1, b"ready".to_vec()));
        send(&mut host, 1, &vec![b'x'; MAX_INPUT]).await;
        for _ in 0..64 {
            send(&mut host, 1, b"y").await;
            send(&mut host, 2, &[0, 80, 0, 24]).await;
        }
        send(&mut host, 4, &[]).await;
        let (tag, exit) = read(&mut host).await;
        assert_eq!(tag, 3);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&exit).unwrap(),
            json!({"code":null,"signal":9,"cancelled":true})
        );
        drop(host);
        done.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn excess_terminal_input_cancels_the_blocked_pty() {
        let (mut host, done) = session("stty raw -echo; printf ready; exec sleep 30", true);
        assert_eq!(read(&mut host).await, (1, b"ready".to_vec()));
        for _ in 0..=PTY_INPUT_BYTES / MAX_INPUT {
            send(&mut host, 1, &vec![b'x'; MAX_INPUT]).await;
        }
        let (tag, exit) = read(&mut host).await;
        assert_eq!(tag, 3);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&exit).unwrap()["cancelled"],
            true
        );
        drop(host);
        done.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn retained_slave_and_late_typing_cannot_delay_or_lose_exit() {
        let who = SocketOwner {
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
        };
        let mut cmd = Command::from(crate::process_security::child_command("/bin/sh", 0));
        cmd.env_clear()
            .args(["-c", "printf final; exit 9"])
            .kill_on_drop(true);
        let master = terminal(&mut cmd, [80, 24], who).unwrap();
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        // Keep the command's slave handles open, like a background process
        // that retained its standard descriptors after starting a new session.
        let (mut host, guest) = UnixStream::pair().unwrap();
        let slots = tokio::sync::Semaphore::new(1);
        let mut slot = Some(slots.try_acquire().unwrap());
        let controller = async {
            assert_eq!(read(&mut host).await, (1, b"final".to_vec()));
            let (tag, exit) = read(&mut host).await;
            assert_eq!(tag, 3);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&exit).unwrap()["code"],
                9
            );
            assert_eq!(slots.available_permits(), 1);
            assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
            send(&mut host, 1, b"x").await;
            host.shutdown().await.unwrap();
        };
        timeout(Duration::from_secs(4), async {
            let agent = run(guest, &mut child, pid, Some(master), who.uid, &mut slot);
            let (result, ()) = tokio::join!(agent, controller);
            result.unwrap();
        })
        .await
        .unwrap();
        drop(cmd);
    }

    #[tokio::test]
    async fn stalled_pty_reader_does_not_block_worker_or_cancel() {
        let (mut terminal, running) = session("exec yes output", true);
        assert_eq!(read(&mut terminal).await.0, 1);
        let (mut worker, done) = session("cat", false);
        send(&mut worker, 1, b"payload").await;
        send(&mut worker, 3, &[]).await;
        assert_eq!(read(&mut worker).await, (1, b"payload".to_vec()));
        assert_eq!(read(&mut worker).await.0, 3);
        done.await.unwrap().unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        assert!(!running.is_finished());
        send(&mut terminal, 4, &[]).await;
        loop {
            let (tag, payload) = read(&mut terminal).await;
            if tag == 3 {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["cancelled"],
                    true
                );
                break;
            }
            assert_eq!(tag, 1);
        }
        drop(terminal);
        running.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn malformed_or_oversized_input_is_refused_before_reading_payload() {
        for (tty, header) in [
            (false, [2, 0, 0, 0, 4]),
            (true, [3, 0, 0, 0, 0]),
            (true, [2, 0, 0, 0, 3]),
            (true, [1, 0, 1, 0, 1]),
            (false, [1, 255, 255, 255, 255]),
            (false, [4, 0, 0, 0, 1]),
        ] {
            let (mut client, socket) = UnixStream::pair().unwrap();
            let budget = tty.then(|| Semaphore::new(PTY_INPUT_BYTES));
            let (tx, _rx) = mpsc::channel(1);
            client.write_all(&header).await.unwrap();
            let mut reader = socket.into_split().0;
            let input = read_input(&mut reader, budget.as_ref(), tx);
            assert!(
                timeout(Duration::from_secs(1), input)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn refuses_symlinks_in_untrusted_working_directory_and_pins_the_original_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let original = root.join("original");
        let renamed = root.join("renamed");
        std::fs::create_dir(&original).unwrap();
        let dir = directory(&original).unwrap();
        let fd_link = format!("/proc/self/fd/{}", dir.as_raw_fd());
        std::fs::rename(&original, &renamed).unwrap();
        std::os::unix::fs::symlink("/", &original).unwrap();
        assert_eq!(std::fs::read_link(fd_link).unwrap(), renamed);
        assert!(directory(&original).is_err());
        assert!(directory(&original.join("tmp")).is_err());
        assert!(directory(&root.join("..")).is_err());
    }
}
