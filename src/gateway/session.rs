use super::Runtime;
use super::model::{LocalListenerStatus, SessionMarker, SessionStatus};
use super::token::random_hex_token;
use crate::config::LocalSshConfig;
use crate::context::RuntimeContext;
use crate::fileutil::write_private_file;
use crate::paths;
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

impl Runtime {
    fn lifecycle_lock_path(&self) -> PathBuf {
        self.identity
            .user
            .state_dir()
            .join("locks")
            .join(format!("{}.lock", self.identity.container_name))
    }

    pub(super) async fn acquire_lifecycle_lock(&self) -> anyhow::Result<FileLock> {
        let lock_path = self.lifecycle_lock_path();
        tokio::task::spawn_blocking(move || {
            let file = open_lock(&lock_path, true)?;
            file.lock()
                .with_context(|| format!("lock {}", lock_path.display()))?;
            Ok(FileLock { file, lock_path })
        })
        .await
        .context("join lifecycle lock task")?
    }

    pub(super) fn try_lifecycle_lock(&self) -> anyhow::Result<Option<FileLock>> {
        try_existing_lock(&self.lifecycle_lock_path())
    }

    // A separate open per invocation keeps concurrent holds independent, even
    // within one HTTP server process. Never replace or unlink this lock file.
    pub(super) fn hold_session(&self) -> anyhow::Result<FileLock> {
        hold_session_lock(&self.lifecycle_lock_path().with_extension("hold"))
    }

    // Caller holds the lifecycle lock, so a new session cannot enter between
    // this nonblocking probe and the caller's cleanup decision.
    pub(super) fn sessions_busy(&self) -> anyhow::Result<bool> {
        let path = self.lifecycle_lock_path().with_extension("hold");
        Ok(try_existing_lock(&path)?.is_none())
    }

    // Separate containers can render the same workspace. Serialize automatic
    // deletion with all users of that path, even if the guest erases markers.
    fn workspace_lock_path(&self) -> anyhow::Result<PathBuf> {
        let path = crate::paths::physical(&self.paths.workspace)?;
        let key = Sha256::digest(path.as_os_str().as_encoded_bytes());
        Ok(self
            .lifecycle_lock_path()
            .with_file_name(format!("{key:x}.workspace")))
    }

    pub(super) fn hold_workspace(&self) -> anyhow::Result<FileLock> {
        hold_workspace_lock(&self.workspace_lock_path()?, false)
    }

    // The exclusive marker holds this inode until teardown. Process death
    // releases the OS lock, so also remember the existing recovery record.
    // Recovery deletes that record only when the previous owner is settled.
    pub(super) fn bind_owner_workspace(&self, creation: &str) -> anyhow::Result<()> {
        let path = self.workspace_lock_path()?;
        let record = self.record_path(creation);
        let scope = record
            .parent()
            .and_then(Path::file_name)
            .and_then(|v| v.to_str())
            .context("missing recovery scope")?;
        bind_workspace(&path, scope, creation)
    }

    pub(super) fn try_workspace_cleanup_lock(
        &self,
        retiring: Option<&str>,
    ) -> anyhow::Result<Option<FileLock>> {
        let path = self.workspace_lock_path()?;
        let lock = try_existing_lock(&path)?;
        if let Some(held) = &lock {
            let current = retiring.map(|id| self.record_path(id));
            check_owner_reservation(&held.file, &path, current.as_deref())?;
        }
        Ok(lock)
    }

    pub(super) fn has_live_markers(&self) -> anyhow::Result<bool> {
        has_live_markers_in_dir(
            &self.session_marker_dir(),
            Some(&self.identity.container_name),
        )
    }

    pub(super) fn workspace_has_live_markers(&self) -> anyhow::Result<bool> {
        has_live_markers_in_dir(&self.session_marker_dir(), None)
    }

    #[cfg(test)]
    pub(super) fn create_session_marker(&self, kind: &str) -> anyhow::Result<SessionGuard> {
        self.create_session_marker_with_launch(kind, None)
    }

    #[cfg(test)]
    pub(super) fn create_launch_session_marker(&self, kind: &str) -> anyhow::Result<SessionGuard> {
        self.create_session_marker_with_launch(kind, self.identity.launch_name.as_deref())
    }

    #[cfg(test)]
    fn create_session_marker_with_launch(
        &self,
        kind: &str,
        launch: Option<&str>,
    ) -> anyhow::Result<SessionGuard> {
        write_session_marker(self.session_marker_spec(kind, launch)?)
    }

    pub(super) async fn create_session_marker_async(
        &self,
        kind: &str,
        launch_marker: bool,
    ) -> anyhow::Result<SessionGuard> {
        let launch = launch_marker
            .then_some(self.identity.launch_name.as_deref())
            .flatten();
        let spec = self.session_marker_spec(kind, launch)?;
        tokio::task::spawn_blocking(move || write_session_marker(spec))
            .await
            .context("join session marker creation task")?
    }

    fn session_marker_spec(
        &self,
        kind: &str,
        launch: Option<&str>,
    ) -> anyhow::Result<SessionMarkerSpec> {
        Ok(SessionMarkerSpec {
            dir: self.session_marker_dir(),
            workspace_lock: self.workspace_lock_path()?,
            kind: kind.to_string(),
            container: self.identity.container_name.clone(),
            target: self.identity.target_name.clone(),
            launch: launch.map(str::to_string),
            context: self.context.as_map().clone(),
        })
    }

    #[cfg(test)]
    pub(super) fn active_session_markers(&self) -> anyhow::Result<Vec<SessionStatus>> {
        active_session_markers_from_dir(self.session_marker_dir(), self.context.clone())
    }

    pub(super) async fn active_session_markers_async(&self) -> anyhow::Result<Vec<SessionStatus>> {
        let dir = self.session_marker_dir();
        let context = self.context.clone();
        tokio::task::spawn_blocking(move || active_session_markers_from_dir(dir, context))
            .await
            .context("join active session marker task")?
    }

    pub(super) fn session_marker_dir(&self) -> PathBuf {
        self.paths
            .control_sockets
            .owner_dir
            .as_ref()
            .unwrap_or(&self.paths.container_state_dir)
            .join("sessions")
    }

    pub(super) fn prune_owner_markers(&self) {
        let dir = self.session_marker_dir();
        // This also removes stale records after a killed host process.
        let _ = active_session_markers_from_dir(dir.clone(), self.context.clone());
        let _ = std::fs::remove_dir(dir);
    }

    fn local_listener_status_path(&self) -> PathBuf {
        self.paths
            .container_state_dir
            .join("local-ssh-listener.json")
    }

    pub(super) fn active_local_listener_status(
        &self,
    ) -> anyhow::Result<Option<LocalListenerStatus>> {
        let path = self.local_listener_status_path();
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        };
        let status: LocalListenerStatus =
            serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
        if local_listener_is_active(&status) {
            Ok(Some(status))
        } else {
            let _ = std::fs::remove_file(&path);
            Ok(None)
        }
    }

    pub(super) fn write_local_listener_status(
        &self,
        host: &str,
        port: u16,
    ) -> anyhow::Result<LocalListenerGuard> {
        let path = self.local_listener_status_path();
        let status = LocalListenerStatus {
            gateway_pid: std::process::id(),
            gateway_start_time: process_start_time(std::process::id())
                .context("read current gateway process start time")?,
            host: host.to_string(),
            port,
            created_at_ms: unix_time_ms()?,
        };
        write_private_file(&path, &serde_json::to_vec_pretty(&status)?, 0o600)
            .with_context(|| format!("write local listener status {}", path.display()))?;
        Ok(LocalListenerGuard { path })
    }

    pub(super) fn local_ssh_port(&self, configured: &LocalSshConfig) -> anyhow::Result<u16> {
        if let Some(port) = configured.port {
            return Ok(port);
        }
        let path = self.local_listener_status_path();
        let raw = std::fs::read(&path).with_context(|| {
            format!(
                "local_ssh.port is not configured and no active listener status exists at {}",
                path.display()
            )
        })?;
        let status: LocalListenerStatus =
            serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
        if status.host != configured.host || !local_listener_is_active(&status) {
            let _ = std::fs::remove_file(&path);
            anyhow::bail!(
                "local_ssh.port is not configured and listener status is stale; start the local listener first"
            );
        }
        Ok(status.port)
    }
}

fn open_lock(path: &Path, create: bool) -> anyhow::Result<File> {
    let dir = path.parent().context("lock file needs a directory")?;
    if create {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create lock directory {}", dir.display()))?;
    }
    let uid = unsafe { libc::geteuid() };
    let metadata = dir
        .symlink_metadata()
        .with_context(|| format!("inspect lock directory {}", dir.display()))?;
    anyhow::ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "expected a private lock directory at {}",
        dir.display()
    );
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open lock {}", path.display()))?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == uid,
        "invalid lock file {}",
        path.display()
    );
    Ok(file)
}

// The lock stays in state/locks for the lifetime of the workspace. An
// empty file denotes ordinary shared use. Each owner overwrites the same
// fixed-width pair of hex identifiers before authorizing container creation.
fn bind_workspace(path: &Path, scope: &str, creation: &str) -> anyhow::Result<()> {
    let ids = format!("{scope}{creation}");
    anyhow::ensure!(
        scope.len() == 64 && creation.len() == 64 && ids.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid owner recovery identity"
    );
    let file = open_lock(path, false)?;
    file.write_all_at(ids.as_bytes(), 0)?;
    file.sync_all()?;
    File::open(path.parent().context("missing lock directory")?)?.sync_all()?;
    Ok(())
}

fn hold_workspace_lock(path: &Path, exclusive: bool) -> anyhow::Result<FileLock> {
    let file = open_lock(path, true)?;
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .context("workspace is already in use")?;
    check_owner_reservation(&file, path, None)?;
    Ok(FileLock {
        file,
        lock_path: path.to_owned(),
    })
}

// While finishing a tracked session, only its own record may still be live.
fn check_owner_reservation(
    file: &File,
    path: &Path,
    retiring: Option<&Path>,
) -> anyhow::Result<()> {
    let len = file.metadata()?.len();
    if len != 0 {
        anyhow::ensure!(len == 128, "incomplete owner reservation");
        let mut ids = [0; 128];
        file.read_exact_at(&mut ids, 0)?;
        anyhow::ensure!(
            ids.iter().all(u8::is_ascii_hexdigit),
            "invalid owner reservation"
        );
        let (scope, id) = std::str::from_utf8(&ids)?.split_at(64);
        let state = path
            .parent()
            .and_then(Path::parent)
            .context("missing lock directory")?;
        let recovery = state
            .join("reconcile")
            .join(scope)
            .join(format!("{id}.json"));
        anyhow::ensure!(
            retiring == Some(recovery.as_path()) || !recovery.try_exists()?,
            "previous workspace owner still needs cleanup"
        );
    }
    Ok(())
}

fn hold_session_lock(path: &Path) -> anyhow::Result<FileLock> {
    let file = open_lock(path, true)?;
    file.try_lock_shared()
        .with_context(|| format!("hold session {}", path.display()))?;
    Ok(FileLock {
        file,
        lock_path: path.into(),
    })
}

// A missing lock is inconclusive. Even an apply run must not create a fresh
// inode to probe for activity on an existing container.
fn try_existing_lock(path: &Path) -> anyhow::Result<Option<FileLock>> {
    let file = open_lock(path, false)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(FileLock {
            file,
            lock_path: path.into(),
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {}", path.display()))
        }
    }
}

struct SessionMarkerSpec {
    dir: PathBuf,
    workspace_lock: PathBuf,
    kind: String,
    container: String,
    target: String,
    launch: Option<String>,
    context: BTreeMap<String, String>,
}

fn write_session_marker(spec: SessionMarkerSpec) -> anyhow::Result<SessionGuard> {
    let workspace = hold_workspace_lock(&spec.workspace_lock, spec.kind == "owner")?;
    paths::ensure_private_dir(&spec.dir)?;
    let id = generate_session_id_value()?;
    let path = spec.dir.join(format!("{id}.json"));
    let marker = SessionMarker {
        id,
        kind: spec.kind,
        gateway_pid: std::process::id(),
        gateway_start_time: process_start_time(std::process::id())
            .context("read current gateway process start time")?,
        container: spec.container,
        target: spec.target,
        launch: spec.launch,
        context: spec.context,
        created_at_ms: unix_time_ms()?,
    };
    write_private_file(&path, &serde_json::to_vec_pretty(&marker)?, 0o600)
        .with_context(|| format!("write session marker {}", path.display()))?;
    Ok(SessionGuard {
        path,
        workspace: Some(workspace),
        recovery: None,
    })
}

fn session_marker_paths(
    dir: &Path,
) -> anyhow::Result<impl Iterator<Item = std::io::Result<PathBuf>>> {
    let entries = match dir.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {
            Some(std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?)
        }
        Ok(_) => anyhow::bail!("invalid marker directory {}", dir.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    Ok(entries
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Ok(entry) => {
                let path = entry.path();
                path.extension()
                    .is_some_and(|ext| ext == "json")
                    .then_some(Ok(path))
            }
            Err(err) => Some(Err(err)),
        }))
}

// A marker vetoes a stop for that container, across all contexts. Any live
// marker vetoes workspace deletion. Never prune during these checks.
fn has_live_markers_in_dir(dir: &Path, container: Option<&str>) -> anyhow::Result<bool> {
    let invalid = match dir.symlink_metadata() {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => error.kind() == std::io::ErrorKind::NotADirectory,
    };
    if invalid {
        // Never follow a guest-provided symlink or count a regular file as
        // an owner. The private session lock has already been checked.
        tracing::warn!(path = %dir.display(), "ignoring invalid session marker directory");
        return Ok(false);
    }
    for path in session_marker_paths(dir)? {
        let path = path?;
        match read_session_marker(&path) {
            Ok(marker)
                if container.is_none_or(|name| marker.container == name)
                    && !marker.gateway_start_time.is_empty()
                    && session_marker_is_active(&marker) =>
            {
                return Ok(true);
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "ignoring invalid session marker")
            }
        }
    }
    Ok(false)
}

fn active_session_markers_from_dir(
    dir: PathBuf,
    context: RuntimeContext,
) -> anyhow::Result<Vec<SessionStatus>> {
    let mut sessions = Vec::new();
    for path in session_marker_paths(&dir)? {
        let path = path?;
        match read_session_marker(&path) {
            Ok(marker) if !session_marker_is_active(&marker) => {
                let _ = std::fs::remove_file(&path);
            }
            Ok(marker) if context.matches_stored(&marker.context) => {
                sessions.push(SessionStatus::from(marker));
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to read session marker"
                );
            }
        }
    }
    sessions.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(sessions)
}

#[derive(Debug)]
pub(super) struct FileLock {
    file: File,
    lock_path: PathBuf,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A concurrent fork can retain a duplicate until exec. Release our
        // own lock now so that the next probe sees the actual session count.
        if let Err(error) = self.file.unlock() {
            tracing::warn!(
                path = %self.lock_path.display(),
                error = %error,
                "failed to release Gateway lock"
            );
        }
    }
}

#[derive(Debug)]
pub(super) struct SessionGuard {
    path: PathBuf,
    workspace: Option<FileLock>,
    pub(super) recovery: Option<super::reconcile::Admission>,
}

impl SessionGuard {
    pub(super) fn release_workspace(&mut self) {
        let Some(_hold) = self.workspace.take() else {
            return;
        };
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "failed to remove session marker"
            );
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.release_workspace();
    }
}

#[derive(Debug)]
pub(super) struct LocalListenerGuard {
    path: PathBuf,
}

impl Drop for LocalListenerGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "failed to remove local SSH listener status"
            );
        }
    }
}

pub(super) fn validate_session_id(value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 64
        || value == "."
        || value == ".."
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        anyhow::bail!("invalid session id {value:?}");
    }
    Ok(())
}

fn unix_time_ms() -> anyhow::Result<u128> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system time is before UNIX_EPOCH")?
        .as_millis())
}

pub(super) fn generate_session_id_value() -> anyhow::Result<String> {
    let token = random_hex_token()?;
    Ok(token[..12].to_string())
}

#[cfg(target_os = "linux")]
pub(super) fn process_start_time(pid: u32) -> anyhow::Result<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .with_context(|| format!("read /proc/{pid}/stat"))?;
    parse_process_start_time(&stat)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn process_start_time(pid: u32) -> anyhow::Result<String> {
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .with_context(|| format!("query process start time for pid {pid}"))?;
    if !output.status.success() {
        anyhow::bail!("process {pid} is not active");
    }
    let start_time = String::from_utf8(output.stdout)
        .context("process start time output is not valid UTF-8")?
        .trim()
        .to_string();
    if start_time.is_empty() {
        anyhow::bail!("process {pid} has no start time");
    }
    Ok(start_time)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_process_start_time(stat: &str) -> anyhow::Result<String> {
    let Some((_, rest)) = stat.rsplit_once(") ") else {
        anyhow::bail!("malformed proc stat");
    };
    let start_time = rest
        .split_whitespace()
        .nth(19)
        .ok_or_else(|| anyhow::anyhow!("proc stat missing starttime"))?;
    Ok(start_time.to_string())
}

pub(super) fn read_session_marker(path: &Path) -> anyhow::Result<SessionMarker> {
    // The workspace can be writable inside the guest. A FIFO or a growing
    // file must not hang an unattended probe.
    const MAX_MARKER_BYTES: u64 = 64 * 1024;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open marker {}", path.display()))?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "expected a regular session marker"
    );
    let mut raw = Vec::new();
    file.take(MAX_MARKER_BYTES + 1).read_to_end(&mut raw)?;
    anyhow::ensure!(
        raw.len() as u64 <= MAX_MARKER_BYTES,
        "session marker too large"
    );
    Ok(serde_json::from_slice(&raw)?)
}

pub(super) fn session_marker_is_active(marker: &SessionMarker) -> bool {
    gateway_record_is_active(marker.gateway_pid, &marker.gateway_start_time)
}

pub(super) fn local_listener_is_active(status: &LocalListenerStatus) -> bool {
    gateway_record_is_active(status.gateway_pid, &status.gateway_start_time)
}

fn gateway_record_is_active(gateway_pid: u32, gateway_start_time: &str) -> bool {
    if gateway_pid == std::process::id() {
        return true;
    }
    gateway_pid != 0
        && !gateway_start_time.is_empty()
        && process_start_time(gateway_pid).is_ok_and(|start| start == gateway_start_time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_do_not_create_files_or_wait_for_an_active_lock() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("locks");
        let path = dir.join("guest.lock");
        assert!(try_existing_lock(&path).is_err());
        assert!(!dir.exists());

        drop(open_lock(&path, true).unwrap());
        let lifecycle = try_existing_lock(&path).unwrap().unwrap();
        assert!(try_existing_lock(&path).unwrap().is_none());
        let hold = path.with_extension("hold");
        assert!(try_existing_lock(&hold).is_err());
        assert!(!hold.exists());
        std::os::unix::fs::symlink(&path, &hold).unwrap();
        assert!(try_existing_lock(&hold).is_err());
        drop(lifecycle);
        assert!(try_existing_lock(&path).unwrap().is_some());
    }

    #[test]
    fn owners_exclude_other_session_ids_until_their_record_is_retired() {
        let root = tempfile::tempdir().unwrap();
        let lock = root.path().join("locks/shared.workspace");
        let shared = hold_workspace_lock(&lock, false).unwrap();
        assert!(hold_workspace_lock(&lock, true).is_err());
        drop(shared);
        let owner = hold_workspace_lock(&lock, true).unwrap();
        assert!(hold_workspace_lock(&lock, true).is_err());
        assert!(hold_workspace_lock(&lock, false).is_err());
        let scope = "a".repeat(64);
        let creation = "b".repeat(64);
        let record = root
            .path()
            .join("reconcile")
            .join(&scope)
            .join(format!("{creation}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "{}").unwrap();
        bind_workspace(&lock, &scope, &creation).unwrap();
        drop(owner);
        for exclusive in [false, true] {
            assert!(hold_workspace_lock(&lock, exclusive).is_err());
        }
        std::fs::remove_file(record).unwrap();
        drop(hold_workspace_lock(&lock, true).unwrap());
        std::fs::write(&lock, b"partial").unwrap();
        assert!(hold_workspace_lock(&lock, false).is_err());
    }

    #[test]
    fn session_holds_last_until_the_final_independent_descriptor_closes() {
        use std::os::fd::AsRawFd;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("locks/guest.hold");
        let first = hold_session_lock(&path).unwrap();
        let second = hold_session_lock(&path).unwrap();
        let flags = unsafe { libc::fcntl(first.file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        assert_eq!(first.file.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(try_existing_lock(&path).unwrap().is_none());
        drop(first);
        assert!(try_existing_lock(&path).unwrap().is_none());
        drop(second);
        assert!(try_existing_lock(&path).unwrap().is_some());
    }

    #[test]
    fn a_forked_descriptor_does_not_extend_a_finished_session() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("locks/workspace");
        let session = hold_session_lock(&path).unwrap();
        // A child between fork and exec has the same open file description,
        // just like this duplicate. CLOEXEC has not closed its copy yet.
        let inherited = session.file.try_clone().unwrap();
        drop(session);
        let cleanup = try_existing_lock(&path)
            .unwrap()
            .expect("workspace must be idle");
        let other_child = cleanup.file.try_clone().unwrap();
        drop(cleanup);
        let _next_session = hold_session_lock(&path).unwrap();
        drop((inherited, other_child));
    }

    #[test]
    fn marker_probes_reject_links_and_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions");
        std::os::unix::fs::symlink(root.path().join("missing"), &dir).unwrap();
        assert!(session_marker_paths(&dir).is_err());
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("marker.json");
        std::os::unix::fs::symlink(root.path().join("missing"), &path).unwrap();
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(read_session_marker(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        File::create(&path).unwrap().set_len(128 * 1024).unwrap();
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(read_session_marker(&path).is_err());
    }

    #[test]
    fn status_preserves_other_live_contexts_and_recovery_only_counts_verified_markers() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions");
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(!dir.exists());
        let guard = write_session_marker(SessionMarkerSpec {
            dir: dir.clone(),
            workspace_lock: root.path().join("locks/workspace"),
            kind: "launch".into(),
            container: "guest".into(),
            target: "worker".into(),
            launch: None,
            context: BTreeMap::from([("tenant".into(), "other".into())]),
        })
        .unwrap();
        let status =
            || active_session_markers_from_dir(dir.clone(), RuntimeContext::empty()).unwrap();
        assert!(status().is_empty());
        assert!(guard.path.exists());
        assert!(has_live_markers_in_dir(&dir, None).unwrap());
        assert!(has_live_markers_in_dir(&dir, Some("guest")).unwrap());
        assert!(!has_live_markers_in_dir(&dir, Some("other")).unwrap());

        let mut marker = read_session_marker(&guard.path).unwrap();
        marker.context.clear();
        marker.gateway_pid = 0;
        std::fs::write(&guard.path, serde_json::to_vec(&marker).unwrap()).unwrap();
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(guard.path.exists());
        assert!(status().is_empty());

        std::fs::write(&guard.path, b"{").unwrap();
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(status().is_empty());
        assert!(guard.path.exists());

        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        marker.gateway_pid = child.id();
        child.wait().unwrap();
        std::fs::write(&guard.path, serde_json::to_vec(&marker).unwrap()).unwrap();
        assert!(!has_live_markers_in_dir(&dir, None).unwrap());
        assert!(guard.path.exists());
        assert!(status().is_empty());
        assert!(!guard.path.exists());
    }

    #[test]
    fn generated_session_ids_are_short_lower_hex() {
        let id = generate_session_id_value().unwrap();

        assert_eq!(id.len(), 12);
        assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert!(id.chars().all(|ch| !ch.is_ascii_uppercase()));
    }

    #[test]
    fn explicit_session_id_validation_keeps_existing_shape() {
        validate_session_id("x9k2p.custom_id").unwrap();
        assert!(validate_session_id(".").is_err());
        assert!(validate_session_id("..").is_err());
    }
}
