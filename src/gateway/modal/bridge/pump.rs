//! Stream data outside the asynchronous executor. Never set O_NONBLOCK on
//! duplicated caller descriptors: that would change the caller's file flags.
use super::{Exit, Failure, Streams, fail, wire::Complete};
use anyhow::Result;
use std::fs::File;
use std::io::{self, IsTerminal, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub(super) struct Pipes {
    pub stdin: PipeWriter,
    pub stdout: PipeReader,
    pub stderr: PipeReader,
}

#[derive(Default)]
struct Count {
    bytes: u64,
    eof: bool,
    discarded: bool,
}

fn ready(fd: &impl AsRawFd, events: libc::c_short, cancel: &PipeReader) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd {
            fd: cancel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: fd.as_raw_fd(),
            events,
            revents: 0,
        },
    ];
    loop {
        // The cancellation writer is dropped on completion, signal, timeout,
        // or future cancellation. An idle producer need not send another byte.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } > 0 {
            return Ok(fds[0].revents == 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

const INPUT: &str = "input_incomplete";
const OUTPUT: &str = "output_incomplete";
const BUFFER: usize = 64 * 1024;

fn output_limit(file: &File) -> usize {
    // Never issue a large blocking write to an inherited pipe after POLLOUT.
    if file.metadata().is_ok_and(|m| m.is_file()) {
        BUFFER
    } else {
        libc::PIPE_BUF
    }
}

fn copy(
    mut src: impl Read + AsRawFd,
    mut dest: impl Write + AsRawFd,
    stop: PipeReader,
    input: bool,
    write_limit: usize,
    failures: &mpsc::Sender<&'static str>,
) -> io::Result<Count> {
    let mut buf = [0u8; BUFFER];
    let mut result = Count::default();
    while ready(&src, libc::POLLIN, &stop)? {
        let n = match src.read(&mut buf) {
            Ok(0) => {
                result.eof = true;
                break;
            }
            Ok(n) => n,
            Err(e) if retry(&e) => continue,
            Err(e) => return Err(e),
        };
        let mut bytes = &buf[..n];
        while !bytes.is_empty() && !result.discarded {
            if !ready(&dest, libc::POLLOUT, &stop)? {
                return Ok(result);
            }
            let len = bytes.len().min(write_limit);
            match dest.write(&bytes[..len]) {
                Ok(n) if n > 0 => {
                    result.bytes += n as u64;
                    bytes = &bytes[n..];
                }
                Err(e) if retry(&e) => continue,
                // A verified guest exit may precede complete consumption.
                Err(e) if input && e.kind() == io::ErrorKind::BrokenPipe => return Ok(result),
                _ if !input => {
                    let _ = failures.try_send(OUTPUT);
                    result.discarded = true;
                }
                _ => return Err(io::ErrorKind::WriteZero.into()),
            }
        }
        // Keep counting bytes drained from the helper after a sink fails.
        // They must match its completion report even though delivery failed.
        result.bytes += bytes.len() as u64;
    }
    Ok(result)
}

struct Worker {
    stop: Option<PipeWriter>,
    done: oneshot::Receiver<io::Result<Count>>,
    failure: &'static str,
}

impl Worker {
    fn output(
        name: &'static str,
        src: PipeReader,
        dest: File,
        failures: mpsc::Sender<&'static str>,
    ) -> Result<Self> {
        let limit = output_limit(&dest);
        Self::start(name, src, dest, false, limit, failures).map_err(|_| fail(OUTPUT, "stream"))
    }

    fn start(
        name: &'static str,
        src: impl Read + AsRawFd + Send + 'static,
        dest: impl Write + AsRawFd + Send + 'static,
        input: bool,
        write_limit: usize,
        failures: mpsc::Sender<&'static str>,
    ) -> io::Result<Self> {
        let (cancel, stop) = io::pipe()?;
        let (tx, done) = oneshot::channel();
        let failure = if input { INPUT } else { OUTPUT };
        // A blocking file syscall must not pin Tokio's runtime at CLI shutdown.
        // The thread owns duplicated FDs and a single fixed-size buffer.
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let result = copy(src, dest, cancel, input, write_limit, &failures);
                if result.is_err() {
                    let _ = failures.try_send(failure);
                }
                let _ = tx.send(result);
            })?;
        Ok(Worker {
            stop: Some(stop),
            done,
            failure,
        })
    }

    async fn finish(self) -> Result<Count> {
        match self.done.await {
            Ok(Ok(count)) => Ok(count),
            _ => Err(fail(self.failure, "stream")),
        }
    }
}

impl Streams {
    pub(super) fn open(self) -> io::Result<(File, File, File)> {
        fn file(selected: Option<File>, fallback: impl AsFd) -> io::Result<File> {
            match selected {
                Some(file) => Ok(file),
                None => Ok(fallback.as_fd().try_clone_to_owned()?.into()),
            }
        }
        let stdin = file(self.stdin, io::stdin())?;
        Ok((
            if stdin.is_terminal() {
                File::open("/dev/null")?
            } else {
                stdin
            },
            file(self.stdout, io::stdout())?,
            file(self.stderr, io::stderr())?,
        ))
    }
}

pub(super) async fn stream(
    pipes: Pipes,
    caller: (File, File, File),
    completion: impl Future<Output = Result<Complete>>,
) -> Result<Exit> {
    let (failures, mut errors) = mpsc::channel(3);
    let (stdin, stdout, stderr) = caller;
    let mut input = Worker::start(
        "modal-stdin",
        stdin,
        pipes.stdin,
        true,
        BUFFER,
        failures.clone(),
    )
    .map_err(|_| fail(INPUT, "stream"))?;
    let output = Worker::output("modal-stdout", pipes.stdout, stdout, failures.clone())?;
    let error = Worker::output("modal-stderr", pipes.stderr, stderr, failures)?;
    let pending = async move {
        let report = completion.await?;
        // A producer may still be writing or may hold an idle pipe open.
        drop(input.stop.take());
        let (i, o, e) = tokio::try_join!(input.finish(), output.finish(), error.finish())?;
        if !report.stdout_eof
            || !report.stderr_eof
            || !o.eof
            || !e.eof
            || report.stdout_bytes != o.bytes
            || report.stderr_bytes != e.bytes
        {
            return Err(fail(OUTPUT, "stream"));
        }
        if report.stdin_bytes > i.bytes
            || (report.stdin_eof && (!i.eof || report.stdin_bytes != i.bytes))
        {
            return Err(fail(INPUT, "stream"));
        }
        if o.discarded || e.discarded {
            return Err(Failure {
                category: OUTPUT,
                stage: "stream",
                observed_exit: Some(report.exit_code.into()),
                signal_exit: None,
            }
            .into());
        }
        tracing::debug!(
            stdin_bytes = i.bytes,
            stdout_bytes = o.bytes,
            stderr_bytes = e.bytes,
            stdin_eof = report.stdin_eof,
            "Modal byte stream completed"
        );
        Ok(Exit {
            exit_code: report.exit_code.into(),
            stdin_eof: report.stdin_eof,
        })
    };
    tokio::pin!(pending);
    tokio::select! {
        biased;
        Some(category) = errors.recv() => {
            // Let the helper drain a short remainder without concealing failure.
            if category == OUTPUT
                && let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(2), pending).await
                && super::observed_exit(&error).is_some()
            {
                return Err(error);
            }
            Err(fail(category, "stream"))
        }
        result = &mut pending => result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_files_accept_a_full_buffer() {
        assert_eq!(output_limit(&tempfile::tempfile().unwrap()), BUFFER);
    }

    #[tokio::test]
    async fn cancels_a_blocked_input_without_changing_shared_flags() {
        let (src, _producer) = io::pipe().unwrap();
        let (_reader, tx) = io::pipe().unwrap();
        let original = src.try_clone().unwrap();
        let flags = || unsafe { libc::fcntl(original.as_raw_fd(), libc::F_GETFL) };
        let initial = flags();
        let (errors, _rx) = mpsc::channel(1);
        let mut worker = Worker::start("input", src, tx, true, BUFFER, errors).unwrap();
        assert_eq!(flags(), initial);
        drop(worker.stop.take());
        let count = tokio::time::timeout(Duration::from_secs(1), worker.finish())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count.bytes, 0);
        assert!(!count.eof);
        assert_eq!(flags(), initial);
    }

    #[tokio::test]
    async fn full_output_can_be_cancelled_while_destination_stays_open() {
        let (mut src, mut tx) = io::pipe().unwrap();
        let (rx, sink) = io::pipe().unwrap();
        let (errors, _rx) = mpsc::channel(1);
        let sink = File::from(std::os::fd::OwnedFd::from(sink));
        assert_eq!(output_limit(&sink), libc::PIPE_BUF);
        let mut worker = Worker::output("output", src.try_clone().unwrap(), sink, errors).unwrap();
        let producer = std::thread::spawn(move || {
            let _ = tx.write_all(&vec![25u8; 4 * 1024 * 1024]);
        });
        let mut output = rx.try_clone().unwrap();
        assert_eq!(output.read(&mut [0]).unwrap(), 1);
        drop(worker.stop.take());
        let count = tokio::time::timeout(Duration::from_secs(1), worker.finish())
            .await
            .unwrap()
            .unwrap();
        assert!(!count.eof);
        // The producer can finish even though the destination is still open.
        src.read_to_end(&mut Vec::new()).unwrap();
        producer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    async fn full_disk(completion: impl Future<Output = Result<Complete>>) -> anyhow::Error {
        let (_reader, stdin) = io::pipe().unwrap();
        let (stdout, mut writer) = io::pipe().unwrap();
        writer.write_all(b"lost").unwrap();
        drop(writer);
        let (stderr, empty) = io::pipe().unwrap();
        drop(empty);
        let files = (
            File::open("/dev/null").unwrap(),
            File::options().write(true).open("/dev/full").unwrap(),
            File::options().write(true).open("/dev/null").unwrap(),
        );
        let result = stream(
            Pipes {
                stdin,
                stdout,
                stderr,
            },
            files,
            completion,
        )
        .await;
        let err = result.err().expect("disk error");
        assert_eq!(super::super::category(&err), OUTPUT);
        err
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reports_disk_errors_but_retains_verified_exit_only_for_matching_counts() {
        for (exit_code, stdout_bytes, observed) in
            [(0, 4, Some(0)), (17, 4, Some(17)), (0, 3, None)]
        {
            let err = full_disk(async {
                Ok(Complete {
                    exit_code,
                    stdin_bytes: 0,
                    stdout_bytes,
                    stderr_bytes: 0,
                    stdin_eof: false,
                    stdout_eof: true,
                    stderr_eof: true,
                })
            })
            .await;
            assert_eq!(super::super::observed_exit(&err), observed);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn failed_output_drain_waits_at_most_two_seconds_for_a_stuck_helper() {
        let start = tokio::time::Instant::now();
        let err = full_disk(std::future::pending()).await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(super::super::observed_exit(&err), None);
    }
}
