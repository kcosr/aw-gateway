//! Independent workers service the three binary pipes. In particular, a
//! diagnostic, an early ACK or a failed producer cannot block another pipe.
use super::{
    filters::Rules,
    receive::{Destination, Staged},
    send::{self, Source},
};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio_util::sync::CancellationToken;

pub(in crate::gateway) struct Transfer {
    pub(in crate::gateway) stdin: File,
    pub(in crate::gateway) stdout: File,
    pub(in crate::gateway) stderr: File,
    pub(in crate::gateway) completion: Completion,
}

pub(in crate::gateway) struct Completion {
    pub(in crate::gateway) cancel: CancellationToken,
    pub(in crate::gateway) sender_failed: CancellationToken,
    pub(in crate::gateway) upload: Option<PathBuf>,
    work: Work,
    errors: JoinHandle<Result<Option<&'static str>>>,
}

type Digest = [u8; 32];

enum Work {
    Upload {
        sender: JoinHandle<Result<Digest>>,
        ack: JoinHandle<Result<Digest>>,
    },
    Download(JoinHandle<Result<(Staged, io::PipeWriter)>>),
}

fn encode(source: Source, pipe: impl Write, compress: bool) -> Result<Digest> {
    let mut output = BufWriter::with_capacity(256 * 1024, pipe);
    let digest = if compress {
        let mut encoder = GzEncoder::new(&mut output, Compression::fast());
        let digest = send::send(source, &mut encoder)?;
        encoder.finish()?;
        digest
    } else {
        send::send(source, &mut output)?
    };
    output.flush()?;
    Ok(digest)
}

fn decode(pipe: impl Read, destination: Destination, compress: bool) -> Result<Staged> {
    let mut reader = BufReader::with_capacity(256 * 1024, pipe);
    if !compress {
        return destination.receive(&mut reader);
    }
    // The guest uses zlib's fixed minimal header. Refuse optional fields
    // (notably arbitrary-length file names and comments) before parsing.
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    ensure!(header == [31, 139, 8, 0], "unexpected copy gzip header");
    let mut decoder = GzDecoder::new(header.as_slice().chain(reader));
    let staged = destination.receive(&mut decoder)?;
    let mut end = [0; 1];
    ensure!(
        decoder.read(&mut end)? == 0 && decoder.into_inner().fill_buf()?.is_empty(),
        "trailing copy gzip data"
    );
    Ok(staged)
}

fn acknowledgement(mut input: impl Read) -> Result<Digest> {
    let mut digest = [0; 32];
    input
        .read_exact(&mut digest)
        .context("missing copy acknowledgement")?;
    ensure!(
        input.read(&mut [0; 1])? == 0,
        "unexpected copy acknowledgement"
    );
    Ok(digest)
}

fn diagnostic(mut pipe: impl Read) -> Result<Option<&'static str>> {
    // Drain completely, but never relay untrusted stderr or terminal controls.
    let mut prefix = Vec::new();
    pipe.by_ref().take(128).read_to_end(&mut prefix)?;
    io::copy(&mut pipe, &mut io::sink())?;
    let known = [
        "cancelled",
        "invalid_path",
        "invalid_stream",
        "unsupported_entry",
        "limit_exceeded",
        "source_changed",
        "path_not_found",
        "destination_exists",
        "permission_denied",
        "no_space",
        "io_error",
    ];
    Ok(known
        .into_iter()
        .find(|reason| prefix == format!("AWCP:{reason}\n").as_bytes()))
}

fn partner<T: Send + 'static>(
    cancel: &CancellationToken,
    closed_pipe: io::ErrorKind,
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> JoinHandle<Result<T>> {
    let cancel = cancel.clone();
    spawn_blocking(move || {
        let result = task();
        if let Err(error) = &result {
            // An early guest refusal closes stdin before it reports why.
            // Give the command a chance to return its own diagnostic.
            // Only a reader sees pipe EOF. UnexpectedEof on an upload
            // producer means a truncated local file and must cancel.
            if !error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == closed_pipe)
            {
                cancel.cancel();
            }
        }
        result
    })
}

// There is no reader yet. Preload the complete bounded packet or refuse
// before startup. Only this private write end gets nonblocking mode.
fn preload(pipe: &mut io::PipeWriter, packet: &[u8]) -> Result<()> {
    // SAFETY: the live pipe owns its write descriptor exclusively.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error()).context("prepare copy filter pipe");
    }
    pipe.write_all(packet)
        .context("copy filters do not fit the guest input pipe")
}

impl Transfer {
    pub(super) fn new(
        source: Option<Source>,
        download: Option<(PathBuf, Option<Rules>)>,
        upload: Option<PathBuf>,
        compress: bool,
    ) -> Result<Self> {
        let (stdin, mut producer) = io::pipe()?;
        let (consumer, stdout) = io::pipe()?;
        let (diagnostics, stderr) = io::pipe()?;
        // A failed producer cancels the operation, but an invalid ACK,
        // failed download or external cancellation must not imply a source
        // error. Modal grants more time only to an in-flight upload.
        let sender_failed = CancellationToken::new();
        let cancel = sender_failed.child_token();
        let work = match source {
            Some(source) => Work::Upload {
                sender: partner(&sender_failed, io::ErrorKind::BrokenPipe, move || {
                    encode(source, producer, compress)
                }),
                ack: partner(&cancel, io::ErrorKind::UnexpectedEof, move || {
                    acknowledgement(consumer)
                }),
            },
            None => {
                let (path, rules) = download.context("missing download destination")?;
                let mut destination = Destination::prepare(&path)?;
                if let Some(rules) = rules {
                    preload(&mut producer, &rules.packet)?;
                    destination.set_filters(rules)?;
                }
                Work::Download(partner(&cancel, io::ErrorKind::UnexpectedEof, move || {
                    // On failure, EOF asks the remote sender to stop. On success
                    // hold stdin open until the command has finished.
                    let staged = decode(consumer, destination, compress)?;
                    Ok((staged, producer))
                }))
            }
        };
        let errors = spawn_blocking(move || diagnostic(diagnostics));
        Ok(Self {
            stdin: File::from(OwnedFd::from(stdin)),
            stdout: File::from(OwnedFd::from(stdout)),
            stderr: File::from(OwnedFd::from(stderr)),
            completion: Completion {
                cancel,
                sender_failed,
                upload,
                work,
                errors,
            },
        })
    }
}

impl Completion {
    pub(in crate::gateway) async fn finish(self, result: Result<i32>) -> Result<i32> {
        let ready = match self.work {
            Work::Upload { sender, ack } => {
                let (sent, received) = tokio::join!(sender, ack);
                sent?.and_then(|digest| {
                    ensure!(digest == received??, "copy acknowledgement digest mismatch");
                    Ok(None)
                })
            }
            Work::Download(worker) => worker.await?.map(|(staged, _)| Some(staged)),
        };
        let reason = self.errors.await??;
        // The guest may report cancellation or a truncated stream after a
        // local filesystem error. Report the original failure in this case.
        if self.cancel.is_cancelled()
            && let Err(e) = ready
        {
            return Err(e.context("file transfer failed"));
        }
        if let Some(reason) = reason {
            anyhow::bail!("guest copy failed ({reason})");
        }
        let code = result?;
        if code != 0 {
            if code == 127 {
                eprintln!("aw-gateway: cp requires python3 in the guest");
            } else {
                eprintln!("aw-gateway: copy command exited with code {code}");
            }
            return Ok(code);
        }
        let stage = ready?;
        ensure!(!self.cancel.is_cancelled(), "file transfer canceled");
        if let Some(stage) = stage {
            stage.publish()?;
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn local_truncation_cancels_an_upload_and_takes_precedence_over_guest_diagnostics() {
        use io::ErrorKind::{BrokenPipe, UnexpectedEof};
        let sender_failed = CancellationToken::new();
        let cancel = sender_failed.child_token();
        let sender = partner(&sender_failed, BrokenPipe, || -> Result<Digest> {
            Err(io::Error::from(UnexpectedEof)).context("read copy source")
        });
        let ack = partner(&cancel, UnexpectedEof, || acknowledgement(io::empty()));
        let completion = Completion {
            cancel: cancel.clone(),
            sender_failed,
            upload: Some("/tmp/out".into()),
            work: Work::Upload { sender, ack },
            errors: spawn_blocking(|| diagnostic(&b"AWCP:invalid_stream\n"[..])),
        };
        let error = completion.finish(Ok(1)).await.unwrap_err();
        assert!(cancel.is_cancelled());
        assert!(format!("{error:#}").contains("read copy source"));
    }

    #[test]
    fn gzip_requires_one_complete_member_and_no_extra_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        let dst = dir.path().join("dst");
        fs::write(&file, b"binary\0\xff").unwrap();
        let mut compressed = Vec::new();
        encode(send::scan(&file).unwrap(), &mut compressed, true).unwrap();
        let mut corrupt = compressed.clone();
        let n = corrupt.len();
        corrupt[n - 8] ^= 1;
        for invalid in [
            corrupt,
            compressed[..n - 1].to_vec(),
            [compressed.as_slice(), &[0u8]].concat(),
            compressed.repeat(2),
        ] {
            assert!(decode(&invalid[..], Destination::prepare(&dst).unwrap(), true).is_err());
            assert!(!dst.exists());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
        let stage = decode(
            compressed.as_slice(),
            Destination::prepare(&dst).unwrap(),
            true,
        )
        .unwrap();
        assert!(!dst.exists());
        stage.publish().unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"binary\0\xff");
    }

    #[test]
    fn accept_only_framed_receipts_and_static_diagnostics() {
        assert_eq!(acknowledgement(&[0u8; 32][..]).unwrap(), [0; 32]);
        for n in [0, 31, 33, 8192] {
            assert!(acknowledgement(&vec![0u8; n][..]).is_err());
        }
        assert_eq!(
            diagnostic(&b"AWCP:no_space\n"[..]).unwrap(),
            Some("no_space")
        );
        assert_eq!(diagnostic(&b"AWCP:no_space\n\x1b[1m"[..]).unwrap(), None);
        assert_eq!(diagnostic(&vec![b'x'; 1024 * 1024][..]).unwrap(), None);
    }
}
