//! Decode exactly one untrusted tree. Only the caller can authorize publication
//! after checking the outer framing, transport and foreground command result.
use super::{MAGIC, MAX_BYTES, MAX_ENTRIES, MAX_PATH, filters::Rules, validate_relative};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

const ROOT: &str = "item";
const CHUNK: usize = 256 * 1024;

pub(super) struct Staged {
    scratch: TempDir,
    destination: PathBuf,
    original: Option<fs::Metadata>,
}

fn existing_file(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "copy destination must be a regular file or absent"
            );
            Ok(Some(meta))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("inspect copy destination"),
    }
}

fn unchanged(before: &fs::Metadata, now: &fs::Metadata) -> bool {
    before.dev() == now.dev()
        && before.ino() == now.ino()
        && before.mode() == now.mode()
        && before.size() == now.size()
        && before.mtime() == now.mtime()
        && before.mtime_nsec() == now.mtime_nsec()
        && before.ctime() == now.ctime()
        && before.ctime_nsec() == now.ctime_nsec()
}

impl Staged {
    pub(super) fn publish(self) -> Result<()> {
        let from = self.scratch.path().join(ROOT);
        if let Some(original) = &self.original {
            // The local operator controls the parent throughout this transfer.
            // Also catch accidental destination replacement during a slow copy.
            ensure!(
                from.symlink_metadata()?.is_file()
                    && existing_file(&self.destination)?
                        .is_some_and(|now| unchanged(original, &now)),
                "copy destination changed during transfer"
            );
            fs::rename(from, &self.destination).context("replace copy destination")
        } else {
            // Even an empty directory or a newly arrived regular file must win
            // over a download that began with an absent destination.
            rename_new(&from, &self.destination).context("publish new copy destination")
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both path strings are NUL terminated and live through the call.
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

// Every open is relative to a trusted directory descriptor, one component
// at a time. mkdirat and O_EXCL catch duplicates even on folding filesystems.
pub(super) fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: parent and name remain live and the creation mode is supplied.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by this call.
    Ok(unsafe { File::from_raw_fd(fd) })
}

const DIRECTORY: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

fn create_directory(parent: &File, name: &CStr) -> Result<()> {
    // SAFETY: the directory is open and the single name is NUL terminated.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error()).context("create copy directory");
    }
    open_at(parent, name, DIRECTORY)?.set_permissions(Permissions::from_mode(0o700))?;
    Ok(())
}

// Require the exact parent spelling sent earlier, even when the filesystem
// would also accept another case or Unicode normalization. Fixed-size keys
// bound memory independently of the number of shared path components.
type Directories = HashSet<[u8; 32]>;

fn entry_location(stage: &File, dirs: &Directories, path: &str) -> Result<(File, CString)> {
    let root = CString::new(ROOT)?;
    if path.is_empty() {
        return Ok((stage.try_clone()?, root));
    }
    validate_relative(path).map_err(|_| anyhow::anyhow!("invalid copy entry path"))?;
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let key: [u8; 32] = Sha256::digest(parent.as_bytes()).into();
    ensure!(
        dirs.contains(&key),
        "copy entry requires a preceding parent directory"
    );
    let mut directory = open_at(stage, &root, DIRECTORY)?;
    for component in parent.split_terminator('/') {
        directory = open_at(&directory, &CString::new(component)?, DIRECTORY)?;
    }
    Ok((directory, CString::new(name)?))
}

struct Wire<'a, R> {
    input: &'a mut R,
    hash: Sha256,
    remaining: u64,
}

impl<R: Read> Wire<'_, R> {
    fn read(&mut self, dst: &mut [u8]) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(dst.len() as u64)
            .context("copy exceeds decoded byte limit")?;
        self.input.read_exact(dst).context("read copy stream")?;
        self.hash.update(dst);
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.read(&mut bytes)?;
        Ok(bytes)
    }

    fn finish(self) -> Result<()> {
        let mut expected = [0; 32];
        self.input
            .read_exact(&mut expected)
            .context("read copy digest")?;
        ensure!(self.hash.finalize()[..] == expected, "copy digest mismatch");
        loop {
            match self.input.read(&mut [0]) {
                Ok(0) => return Ok(()),
                Ok(_) => bail!("trailing data after copy digest"),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).context("check copy stream EOF"),
            }
        }
    }
}

fn decode(
    input: &mut impl Read,
    stage: &File,
    replacing: bool,
    max_entries: usize,
    max_bytes: u64,
    filters: Option<&Rules>,
) -> Result<()> {
    let mut wire = Wire {
        input,
        hash: Sha256::new(),
        // Reserve the un-hashed digest. The end byte is part of the hash.
        remaining: max_bytes
            .checked_sub(32)
            .context("copy exceeds decoded byte limit")?,
    };
    ensure!(&wire.array::<5>()? == MAGIC, "invalid copy header");
    let mut dirs = Directories::new();
    let mut names = [0; MAX_PATH];
    let mut buf = vec![0; CHUNK];
    let mut entries = 0;
    loop {
        let [kind] = wire.array()?;
        if kind == b'E' {
            ensure!(entries != 0, "copy stream missing root");
            return wire.finish();
        }
        ensure!(entries < max_entries, "copy exceeds entry limit");
        ensure!(
            matches!(kind, b'D' | b'F' | b'X'),
            "invalid copy entry type"
        );
        let len = u32::from_be_bytes(wire.array()?) as usize;
        let size = u64::from_be_bytes(wire.array()?);
        let mtime = u64::from_be_bytes(wire.array()?);
        ensure!(
            len <= MAX_PATH && (entries == 0) == (len == 0),
            "invalid copy path length"
        );
        ensure!(mtime <= i64::MAX as u64, "invalid copy timestamp");
        if kind == b'D' {
            ensure!(size == 0 && mtime == 0, "invalid copy directory metadata");
            ensure!(
                entries > 0 || !replacing,
                "cannot replace a file with a directory"
            );
        }
        wire.read(&mut names[..len])?;
        ensure!(size < wire.remaining, "copy exceeds decoded byte limit");
        let path = std::str::from_utf8(&names[..len]).context("invalid UTF-8 in copy entry")?;
        let (parent, leaf) = entry_location(stage, &dirs, path)?;
        if let Some(rules) = filters {
            if path.is_empty() {
                ensure!(kind == b'D', "copy exclusions require a directory source");
            } else {
                ensure!(
                    !rules.excludes(path) && (kind != b'D' || !rules.excludes_directory(path)),
                    "copy stream contains excluded entry"
                );
            }
        }
        if kind == b'D' {
            create_directory(&parent, &leaf)?;
            dirs.insert(Sha256::digest(path.as_bytes()).into());
        } else {
            let mut file = open_at(
                &parent,
                &leaf,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            )
            .context("create copy file")?;
            let mut left = size;
            while left > 0 {
                let n = left.min(CHUNK as u64) as usize;
                wire.read(&mut buf[..n])?;
                file.write_all(&buf[..n]).context("write copy file")?;
                left -= n as u64;
            }
            let mode = if kind == b'X' { 0o700 } else { 0o600 };
            file.set_permissions(Permissions::from_mode(mode))?;
            let modified = UNIX_EPOCH
                .checked_add(Duration::from_nanos(mtime))
                .context("unrepresentable copy timestamp")?;
            file.set_modified(modified)?;
            ensure!(
                file.metadata()?.modified()? == modified,
                "destination cannot preserve copy timestamp"
            );
            // File's Drop ignores write errors reported at close. Check them
            // before publication without forcing each staged file to disk.
            // SAFETY: into_raw_fd transfers ownership. Close exactly once.
            if unsafe { libc::close(file.into_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error()).context("close copy file");
            }
        }
        entries += 1;
    }
}

/// Select the destination and verify filesystem support before guest startup.
/// Only a completed decode can turn this reservation into a publishable item.
pub(super) struct Destination {
    directory: File,
    staged: Staged,
    filters: Option<Rules>,
}

impl Destination {
    pub(super) fn prepare(destination: &Path) -> Result<Self> {
        Self::prepare_with(destination, rename_new)
    }

    fn prepare_with(
        destination: &Path,
        exclusive: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> Result<Self> {
        let original = existing_file(destination)?;
        let parent = destination
            .parent()
            .context("copy destination requires a parent")?;
        let scratch = tempfile::Builder::new()
            .prefix(".aw-cp-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .context("create private copy staging directory")?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(scratch.path())?;
        directory.set_permissions(Permissions::from_mode(0o700))?;
        if original.is_none() {
            // Some local or network filesystems reject exclusive rename.
            // Probe inside staging, never by touching the selected name.
            let probe = scratch.path().join("probe");
            let checked = scratch.path().join("checked");
            fs::create_dir(&probe)?;
            exclusive(&probe, &checked).context(
                "new download destinations require a filesystem with exclusive rename support",
            )?;
            fs::remove_dir(checked)?;
        }
        Ok(Self {
            directory,
            filters: None,
            staged: Staged {
                scratch,
                destination: destination.to_owned(),
                original,
            },
        })
    }

    pub(super) fn set_filters(&mut self, rules: Rules) -> Result<()> {
        ensure!(
            self.staged.original.is_none(),
            "cannot download a directory over a regular file"
        );
        self.filters = Some(rules);
        Ok(())
    }

    pub(super) fn receive(self, input: &mut impl Read) -> Result<Staged> {
        decode(
            input,
            &self.directory,
            self.staged.original.is_some(),
            MAX_ENTRIES,
            MAX_BYTES,
            self.filters.as_ref(),
        )?;
        Ok(self.staged)
    }
}

#[cfg(test)]
mod tests;
