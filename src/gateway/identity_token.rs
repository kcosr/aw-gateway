//! Per-user identity token file and bounded, noninteractive helper execution.
use super::identity::validate_identity_token_content;
use anyhow::Context;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

const MAX_TOKEN_BYTES: usize = 4096;
const MAX_STDERR_BYTES: usize = 4096;
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn resolve_file(
    path: &Path,
    helper: Option<&[String]>,
    cancel: Option<&CancellationToken>,
) -> anyhow::Result<String> {
    // Static provisioning stays on its existing preparation path. Cancellation
    // bounds only the helper work.
    if helper.is_some() {
        check_canceled(cancel)?;
    }
    let parent = path.parent().context("identity token needs a directory")?;
    let name = c_name(
        path.file_name()
            .context("identity token needs a filename")?,
    )?;
    let directory = CredentialDirectory::open(parent)?;
    let existing = match &directory {
        Some(directory) => directory.read(&name)?,
        None => None,
    };
    let Some(argv) = helper else {
        // Static provisioning only reads: nothing is created, and a private
        // directory that the user cannot write (for example mode 0500) works.
        return existing.context(
            "identity token is unavailable; configure identity_token.helper or provision a credential",
        );
    };
    match run_helper(argv, HELPER_TIMEOUT, cancel).await {
        Ok(token) => {
            // The credential is static, so concurrent creations fetch the same
            // value and the atomic rename keeps every reader on a complete file.
            if existing.as_deref() != Some(token.as_str()) {
                let directory = match directory {
                    Some(directory) => directory,
                    None => CredentialDirectory::create(parent)?,
                };
                directory.replace(&name, token.as_bytes())?;
            }
            Ok(token)
        }
        Err(HelperFailure::Canceled) => Err(HelperFailure::Canceled.into()),
        Err(HelperFailure::Failed(reason)) => fallback(&reason, existing),
    }
}

fn fallback(reason: &str, existing: Option<String>) -> anyhow::Result<String> {
    let outcome = if existing.is_some() {
        "using the existing identity token file"
    } else {
        "no existing identity token file is available"
    };
    // SSH data and JSON own stdout. A closed stderr must not turn a safe
    // fallback into a panic, including when an SSH client's reader disappears.
    let _ = writeln!(
        std::io::stderr().lock(),
        "warning: identity token helper failed: {reason}; {outcome}"
    );
    existing.with_context(|| {
        format!("identity token helper failed and no existing credential is available: {reason}")
    })
}

struct CredentialDirectory(File, PathBuf);

impl CredentialDirectory {
    /// Opens the directory, or returns `None` when it does not exist.
    fn open(path: &Path) -> anyhow::Result<Option<Self>> {
        let name = c_name(path.as_os_str())?;
        // Normal path resolution may cross symlinked ancestors. O_NOFOLLOW
        // applies to the credential directory itself; subsequent operations are
        // relative to this verified descriptor, never a reopened pathname.
        let directory = match checked_fd(unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        }) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "open identity token directory {} without following its final component",
                        path.display()
                    )
                });
            }
        };
        validate_private(&directory, true)
            .with_context(|| format!("unsafe identity token directory {}", path.display()))?;
        Ok(Some(Self(directory, path.to_path_buf())))
    }

    fn create(path: &Path) -> anyhow::Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .with_context(|| format!("create identity token directory {}", path.display()))?;
        Self::open(path)?
            .with_context(|| format!("open identity token directory {}", path.display()))
    }

    fn read(&self, name: &CString) -> anyhow::Result<Option<String>> {
        let path = self.1.join(OsStr::from_bytes(name.as_bytes()));
        let mut file = match open_at(&self.0, name, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "open identity token file {} without symlinks",
                        path.display()
                    )
                });
            }
        };
        validate_private(&file, false)
            .with_context(|| format!("unsafe identity token file {}", path.display()))?;
        let mut value = Vec::new();
        (&mut file)
            .take((MAX_TOKEN_BYTES + 1) as u64)
            .read_to_end(&mut value)
            .with_context(|| format!("read identity token file {}", path.display()))?;
        let value = std::str::from_utf8(&value)
            .with_context(|| format!("identity token file {} is invalid", path.display()))?;
        validate_identity_token_content(value, &path).map(Some)
    }

    fn replace(&self, name: &CString, value: &[u8]) -> anyhow::Result<()> {
        validate_private(&self.0, true)
            .with_context(|| format!("unsafe identity token directory {}", self.1.display()))?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| anyhow::anyhow!("allocate identity token temporary filename"))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let temporary_name = CString::new(format!(".identity-token.{suffix}.tmp"))?;
        let mut file = open_at(
            &self.0,
            &temporary_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .with_context(|| {
            format!(
                "create identity token temporary file in {}",
                self.1.display()
            )
        })?;
        let result = (|| {
            if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("set identity token file mode");
            }
            file.write_all(value).context("write identity token file")?;
            file.sync_all().context("sync identity token file")?;
            if unsafe {
                libc::renameat(
                    self.0.as_raw_fd(),
                    temporary_name.as_ptr(),
                    self.0.as_raw_fd(),
                    name.as_ptr(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error()).context("replace identity token file");
            }
            self.0.sync_all().context("sync identity token directory")
        })()
        .with_context(|| format!("publish identity token file in {}", self.1.display()));
        if result.is_err() {
            unsafe { libc::unlinkat(self.0.as_raw_fd(), temporary_name.as_ptr(), 0) };
        }
        result
    }
}

fn c_name(name: &OsStr) -> anyhow::Result<CString> {
    CString::new(name.as_bytes()).context("identity token path contains NUL")
}

fn checked_fd(fd: libc::c_int) -> std::io::Result<File> {
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_at(
    directory: &File,
    name: &CString,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> std::io::Result<File> {
    checked_fd(unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    })
}

fn validate_private(file: &File, directory: bool) -> anyhow::Result<()> {
    validate_private_for_user(file, directory, unsafe { libc::geteuid() })
}

fn validate_private_for_user(
    file: &File,
    directory: bool,
    user: libc::uid_t,
) -> anyhow::Result<()> {
    let metadata = file.metadata().context("inspect credential descriptor")?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        anyhow::bail!(
            "expected {}",
            if directory {
                "a directory"
            } else {
                "a regular file"
            }
        );
    }
    if metadata.uid() != user {
        anyhow::bail!("must be owned by the current user");
    }
    if metadata.mode() & 0o077 != 0 {
        anyhow::bail!("must have no group or other permissions");
    }
    if !directory && metadata.nlink() != 1 {
        anyhow::bail!("must not have hard links");
    }
    Ok(())
}

#[derive(Debug)]
enum HelperFailure {
    Failed(String),
    Canceled,
}

impl std::fmt::Display for HelperFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(reason) => f.write_str(reason),
            Self::Canceled => f.write_str("identity token retrieval canceled"),
        }
    }
}
impl std::error::Error for HelperFailure {}

pub(super) fn is_canceled(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<HelperFailure>(),
        Some(HelperFailure::Canceled)
    )
}

fn check_canceled(cancel: Option<&CancellationToken>) -> Result<(), HelperFailure> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        Err(HelperFailure::Canceled)
    } else {
        Ok(())
    }
}

async fn canceled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn run_helper(
    argv: &[String],
    deadline: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<String, HelperFailure> {
    let Some((program, arguments)) = argv.split_first() else {
        return Err(HelperFailure::Failed("no executable configured".into()));
    };
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| HelperFailure::Failed(format!("could not start executable: {error}")))?;
    let mut stdout = child.stdout.take().expect("piped helper stdout");
    let mut stderr = child.stderr.take().expect("piped helper stderr");
    let mut output = Vec::new();
    let mut diagnostic = Vec::new();
    let collected = tokio::select! {
        biased;
        () = canceled(cancel) => Err(HelperFailure::Canceled),
        result = timeout(deadline, async {
            tokio::try_join!(
                read_bounded(&mut stdout, &mut output, MAX_TOKEN_BYTES + 1),
                read_bounded(&mut stderr, &mut diagnostic, MAX_STDERR_BYTES),
                async { child.wait().await.map_err(|_| "could not wait for helper") },
            )
        }) => match result {
            Ok(Ok(((), (), status))) => Ok(status),
            Ok(Err(reason)) => Err(HelperFailure::Failed(reason.into())),
            Err(_) => Err(HelperFailure::Failed("ten-second deadline exceeded".into())),
        },
    };
    let outcome = match collected {
        Ok(status) if status.success() => parse_helper_output(&output)
            .map_err(|_| HelperFailure::Failed("invalid stdout credential".into())),
        Ok(_) => Err(HelperFailure::Failed("non-zero exit status".into())),
        Err(failure) => {
            // Stop and reap a helper that is still running.
            let _ = child.kill().await;
            Err(failure)
        }
    };
    outcome.map_err(|failure| match failure {
        HelperFailure::Failed(reason) => {
            let message = sanitize_stderr(&diagnostic);
            HelperFailure::Failed(if message.is_empty() {
                reason
            } else {
                format!("{reason}: {message}")
            })
        }
        HelperFailure::Canceled => HelperFailure::Canceled,
    })
}

async fn read_bounded(
    reader: &mut (impl AsyncRead + Unpin),
    output: &mut Vec<u8>,
    cap: usize,
) -> Result<(), &'static str> {
    let mut buffer = [0u8; 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|_| "could not read helper output")?;
        if count == 0 {
            return Ok(());
        }
        let available = cap - output.len();
        output.extend_from_slice(&buffer[..count.min(available)]);
        if count > available {
            return Err("helper output exceeded byte limit");
        }
    }
}

fn parse_helper_output(output: &[u8]) -> anyhow::Result<String> {
    let value = output
        .strip_suffix(b"\n")
        .context("missing helper newline")?;
    let value = std::str::from_utf8(value).context("invalid helper encoding")?;
    validate_identity_token_content(value, Path::new("helper stdout"))
}

/// Reduces the helper's stderr to one line without control characters.
fn sanitize_stderr(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|ch| ch.is_whitespace() || !ch.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
