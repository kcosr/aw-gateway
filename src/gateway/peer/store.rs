//! Host-only admission journal. One service owns the directory, including
//! while recovering interrupted work. A spent id is never a fresh reservation.
use super::Record;
use crate::fileutil::{AtomicWritePolicy, DurabilityPolicy, FileModePolicy, atomic_write_file};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MAX_RECORD: u64 = 256 * 1024;
pub(super) const MAX_IDS: usize = 100_000;

pub(super) fn key(caller: &str, session: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{caller}\0{session}")))
}

pub(super) struct Store {
    path: PathBuf,
    directory: File,
    // Directory flock is stable across atomic replacement of individual files.
    issued: usize,
}

impl Drop for Store {
    fn drop(&mut self) {
        // A concurrent fork may hold an inherited descriptor until exec.
        // Release the lock here instead of relying on the last close.
        if let Err(error) = self.directory.unlock() {
            tracing::warn!(%error, "release peer session directory");
        }
    }
}

fn private_dir(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        let parent = path.parent().context("missing state parent")?;
        if !parent.try_exists()? {
            private_dir(parent)?;
        }
        fs::DirBuilder::new().mode(0o700).create(path)?;
        File::open(parent)?.sync_all()?;
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "unsafe state directory"
    );
    Ok(())
}

impl Store {
    pub(super) fn open(root: &Path) -> Result<(Self, Vec<Record>)> {
        ensure!(
            root.is_absolute(),
            "session state requires an absolute path"
        );
        private_dir(root)?;
        let path = root.join("peer-sessions");
        private_dir(&path)?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)?;
        ensure!(
            directory.metadata()?.mode() & 0o077 == 0,
            "peer state must be private"
        );
        directory
            .try_lock()
            .context("lock peer session directory")?;
        let mut records = Vec::new();
        let mut issued = 0;
        for item in fs::read_dir(&path)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid state entry"))?;
            if name.starts_with('.') && name.ends_with(".tmp") {
                fs::remove_file(item.path())?;
                continue;
            }
            ensure!(
                name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid peer state entry"
            );
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(item.path())?;
            let m = f.metadata()?;
            ensure!(
                m.is_file()
                    && m.uid() == unsafe { libc::geteuid() }
                    && m.nlink() == 1
                    && m.mode() & 0o077 == 0
                    && m.len() <= MAX_RECORD,
                "unsafe session record"
            );
            issued += 1;
            let mut bytes = Vec::new();
            f.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
            if bytes == b"spent\n" {
                continue;
            }
            let record: Record = serde_json::from_slice(&bytes).context("decode peer session")?;
            ensure!(
                name == key(&record.caller, &record.session_id)
                    && record.instance.len() == 32
                    && record.instance.bytes().all(|b| b.is_ascii_hexdigit()),
                "session identity mismatch"
            );
            records.push(record);
        }
        Ok((
            Self {
                path,
                directory,
                issued,
            },
            records,
        ))
    }

    fn write(&self, name: &str, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() as u64 <= MAX_RECORD,
            "session record exceeds limit"
        );
        atomic_write_file(
            &self.path.join(name),
            data,
            AtomicWritePolicy::new(
                FileModePolicy::Fixed(0o600),
                DurabilityPolicy {
                    fsync_file: true,
                    fsync_parent_dir: false,
                },
            ),
        )?;
        self.directory.sync_all().context("persist peer metadata")
    }
    pub(super) fn save(&self, record: &Record) -> Result<()> {
        self.write(
            &key(&record.caller, &record.session_id),
            &serde_json::to_vec(record)?,
        )
    }
    pub(super) fn reserve(&mut self, record: &Record) -> Result<bool> {
        ensure!(self.issued < MAX_IDS, "peer metadata capacity exhausted");
        // On a failed directory sync an entry may have been published already.
        // Never replace it with another instance, even before a restart.
        if self
            .path
            .join(key(&record.caller, &record.session_id))
            .try_exists()?
        {
            return Ok(false);
        }
        self.save(record)?;
        self.issued += 1;
        Ok(true)
    }
    pub(super) fn expire(&self, record: &Record) -> Result<()> {
        self.write(&key(&record.caller, &record.session_id), b"spent\n")
    }
}
