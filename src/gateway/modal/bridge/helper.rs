//! A single isolated process. Only the helper's four channel ends cross exec.
use super::{fail, pump::Pipes};
use crate::config::ModalConfig;
use anyhow::Result;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

#[derive(Clone, Copy)]
enum Role {
    Executable,
    Profile,
    Readable,
}

fn trusted(path: &Path, role: Role) -> bool {
    let uid = unsafe { libc::geteuid() };
    let Some(parent) = path.parent() else {
        return false;
    };
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    for dir in parent.ancestors() {
        let Ok(m) = dir.symlink_metadata() else {
            return false;
        };
        let owner = m.uid() == 0 || m.uid() == uid;
        // Sticky system temp roots may contain owned private subdirectories.
        if !m.is_dir()
            || !owner
            || (m.mode() & 0o022 != 0 && !(m.mode() & 0o1000 != 0 && dir != parent))
            || (dir == parent
                && matches!(role, Role::Profile)
                && (m.uid() != uid || m.mode() & 0o077 != 0))
        {
            return false;
        }
    }
    let Ok(m) = path.symlink_metadata() else {
        return false;
    };
    m.is_file()
        && (m.uid() == uid || m.uid() == 0)
        && m.mode() & 0o6022 == 0
        && match role {
            Role::Profile => {
                m.uid() == uid && m.mode() & 0o177 == 0 && m.nlink() == 1 && m.mode() & 0o400 != 0
            }
            Role::Executable => m.mode() & 0o111 != 0,
            Role::Readable => m.mode() & 0o444 != 0,
        }
}

// Compute a bound for systems without close_range. An inherited FD can be
// above the current soft limit if the caller lowered it before invoking us.
// Refuse this fallback when a complete scan would be unbounded or too costly.
fn scan_limit(open_max: libc::c_long) -> Option<RawFd> {
    const MAX_SCAN: RawFd = 1 << 20;
    let mut limit = RawFd::try_from(open_max).ok()?;
    if !(3..=MAX_SCAN).contains(&limit) {
        return None;
    }
    let directory = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    for entry in std::fs::read_dir(directory).ok()? {
        let fd = entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok()?;
        if fd >= MAX_SCAN {
            return None;
        }
        limit = limit.max(fd + 1);
    }
    Some(limit)
}

// Invoked after fork in the child. Use only async-signal-safe syscalls. Mark
// other inherited FDs for close-on-exec, preserving Command's private error pipe.
fn restrict_fds(limit: Option<RawFd>, keep: [RawFd; 4]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let marked = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) == 0
    };
    #[cfg(not(target_os = "linux"))]
    let marked = false;
    if !marked {
        let Some(limit) = limit else {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        };
        for fd in 3..limit {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    return Err(err);
                }
            }
        }
    }
    for fd in keep {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn nonblocking_input() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    // Only our private write end is nonblocking. The caller and the helper
    // retain independent file descriptions with their original status flags.
    let fd = writer.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((reader, writer))
}

pub(super) struct Helper {
    child: Child,
    pub channel: tokio::net::UnixStream,
    pub pipes: Option<Pipes>,
}

fn helper_command(config: &ModalConfig) -> Result<Command> {
    let untrusted = || fail("helper_untrusted", "preflight");
    if let Some(path) = &config.helper {
        if !trusted(path, Role::Executable) {
            return Err(untrusted());
        }
        return Ok(Command::new(path));
    }

    let missing = || fail("helper_missing", "preflight");
    let bundle = super::super::bundle_dir()
        .map_err(|_| missing())?
        .ok_or_else(missing)?;
    let interpreter = bundle.join("python/install/bin/python3.12");
    let entry = bundle.join("bin/main.py");
    for (file, role) in [
        (&interpreter, Role::Executable),
        (&entry, Role::Readable),
        (
            &bundle.join("lib/aw_modal_helper/__init__.py"),
            Role::Readable,
        ),
        (&bundle.join("lib/wheels/modal/__init__.py"), Role::Readable),
    ] {
        if matches!(file.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            return Err(missing());
        }
        if !trusted(file, role) {
            return Err(untrusted());
        }
    }
    // No shell. Even /bin/sh adds variables outside the SDK environment.
    let mut command = Command::new(interpreter);
    command.arg("-IBS").arg(entry);
    Ok(command)
}

impl Helper {
    pub fn spawn(config: &ModalConfig) -> Result<Self> {
        let command = helper_command(config)?;
        if !trusted(&config.config_file, Role::Profile) {
            return Err(fail("credential_untrusted", "preflight"));
        }
        if config
            .ca_file
            .as_ref()
            .is_some_and(|path| !trusted(path, Role::Readable))
        {
            return Err(fail("ca_untrusted", "preflight"));
        }
        Self::isolated(config, command).map_err(|_| fail("unavailable", "preflight"))
    }

    fn isolated(config: &ModalConfig, mut cmd: Command) -> io::Result<Self> {
        let (parent, child) = UnixStream::pair()?;
        parent.set_nonblocking(true)?;
        let channel = tokio::net::UnixStream::from_std(parent)?;
        let (reader, stdin) = nonblocking_input()?;
        let (stdout, writer) = io::pipe()?;
        let (stderr, err_writer) = io::pipe()?;
        let keep = [
            child.as_raw_fd(),
            reader.as_raw_fd(),
            writer.as_raw_fd(),
            err_writer.as_raw_fd(),
        ];
        if keep.iter().any(|fd| *fd < 3) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let limit = scan_limit(unsafe { libc::sysconf(libc::_SC_OPEN_MAX) });
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir("/")
            .env_clear()
            .env("HOME", "/")
            .env("LANG", "C.UTF-8")
            .env("PATH", "/usr/bin:/bin")
            .env("MODAL_CONFIG_PATH", &config.config_file)
            .env("MODAL_PROFILE", &config.profile)
            .env("MODAL_ENVIRONMENT", &config.environment)
            .env("MODAL_SANDBOX_V2", "1")
            .env("AW_MODAL_CONTROL_FD", keep[0].to_string())
            .env("AW_MODAL_STDIN_FD", keep[1].to_string())
            .env("AW_MODAL_STDOUT_FD", keep[2].to_string())
            .env("AW_MODAL_STDERR_FD", keep[3].to_string());
        if let Some(proxy) = &config.proxy_url {
            cmd.env("HTTPS_PROXY", proxy);
        } else {
            cmd.env("MODAL_DISABLE_API_PROXY", "1");
        }
        if let Some(ca) = &config.ca_file {
            cmd.env("MODAL_EXTRA_CA_CERT_FILE", ca);
        }
        // SAFETY: the child owns its descriptor table and all four FDs remain
        // open in the parent through spawn. No parent FD flags are changed.
        unsafe {
            cmd.as_std_mut()
                .process_group(0)
                .pre_exec(move || restrict_fds(limit, keep));
        }
        Ok(Self {
            child: cmd.spawn()?,
            channel,
            pipes: Some(Pipes {
                stdin,
                stdout,
                stderr,
            }),
        })
    }

    pub async fn finish(&mut self) -> Result<()> {
        super::wire::finished(&mut self.channel).await?;
        match self.child.wait().await {
            Ok(status) if status.success() => Ok(()),
            _ => Err(fail("unavailable", "complete")),
        }
    }

    fn kill_group(&mut self) {
        if let Some(pid) = self
            .child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|id| *id > 1)
        {
            // Spawned as process-group leader. PID cannot be reused before wait.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            let _ = self.child.start_kill();
        }
    }

    pub async fn abort(&mut self) {
        // Let the SDK finish a best-effort stdin EOF and detach on controller
        // loss. Don't wait for a peer stuck on bulk I/O or a stalled RPC.
        self.pipes.take();
        let _ = self.channel.shutdown().await;
        // In-flight replies may cross our shutdown. Wait for process exit,
        // so a late acknowledgement cannot interrupt the helper's EOF drain.
        if matches!(
            tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            return;
        }
        self.kill_group();
        if !matches!(
            tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("Modal helper reaping could not be confirmed");
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.kill_group();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tokio::io::AsyncReadExt;

    #[test]
    fn only_the_private_stdin_writer_is_nonblocking() {
        let (reader, writer) = nonblocking_input().unwrap();
        let flags = |fd| unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(flags(reader.as_raw_fd()) & libc::O_NONBLOCK, 0);
        assert_ne!(flags(writer.as_raw_fd()) & libc::O_NONBLOCK, 0);
    }

    #[test]
    fn descriptor_scan_is_bounded_and_includes_fds_above_the_soft_limit() {
        for max in [-1, 0, 1 << 30, libc::c_long::MAX] {
            assert_eq!(scan_limit(max), None);
        }
        let (reader, writer) = io::pipe().unwrap();
        let limit = scan_limit(3).unwrap();
        assert!(limit > reader.as_raw_fd() && limit > writer.as_raw_fd());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn close_range_works_without_a_scan_limit() {
        // Probe only the unrepresentable descriptor UINT_MAX in the parent.
        let supported = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                u32::MAX,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == 0
        };
        let (_reader, writer) = io::pipe().unwrap();
        let keep = [writer.as_raw_fd(); 4];
        let mut cmd = std::process::Command::new("/bin/true");
        // SAFETY: only the child's descriptor flags are changed, using
        // async-signal-safe syscalls while the parent holds writer open.
        unsafe {
            cmd.pre_exec(move || restrict_fds(None, keep));
        }
        if supported {
            assert!(cmd.status().unwrap().success());
        } else {
            assert_eq!(cmd.status().unwrap_err().raw_os_error(), Some(libc::EMFILE));
        }
    }

    #[tokio::test]
    async fn abort_allows_a_late_acknowledgement_to_finish_stdin_cleanup() {
        let (parent, peer) = UnixStream::pair().unwrap();
        parent.set_nonblocking(true).unwrap();
        let mut channel = tokio::net::UnixStream::from_std(parent).unwrap();
        let child = Command::new("/bin/sh")
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .arg("-c")
            .arg("printf ack; read line || printf eof")
            .spawn()
            .unwrap();
        assert_eq!(channel.read_u8().await.unwrap(), b'a');
        let mut helper = Helper {
            child,
            channel,
            pipes: None,
        };
        helper.abort().await;
        assert!(helper.child.wait().await.unwrap().success());
        let mut reply = Vec::new();
        helper.channel.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"ckeof");
    }

    #[test]
    fn checks_files_and_ancestors_before_helper_start() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let file = dir.join("file");
        let set = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        fs::write(&file, b"x").unwrap();
        set(&dir, 0o700);
        set(&file, 0o600);
        assert!(trusted(&file, Role::Profile));
        assert!(!trusted(&file, Role::Executable));
        let link = dir.join("link");
        symlink(&file, &link).unwrap();
        assert!(!trusted(&link, Role::Readable));
        assert!(!trusted(&link, Role::Profile));
        let alias = dir.join("alias");
        symlink(&dir, &alias).unwrap();
        assert!(!trusted(&alias.join("file"), Role::Profile));
        set(&file, 0o640);
        assert!(!trusted(&file, Role::Profile));
        set(&file, 0o755);
        assert!(trusted(&file, Role::Executable));
        assert!(trusted(&file, Role::Readable));
        set(&file, 0o775);
        assert!(!trusted(&file, Role::Executable));
        assert!(!trusted(&file, Role::Readable));
        set(&file, 0o600);
        set(&dir, 0o755);
        assert!(!trusted(&file, Role::Profile));
        set(&dir, 0o777);
        assert!(!trusted(&file, Role::Readable));
        set(&dir, 0o700);
        fs::hard_link(&file, dir.join("other")).unwrap();
        assert!(!trusted(&file, Role::Profile));
    }
}
