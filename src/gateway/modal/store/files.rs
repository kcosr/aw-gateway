//! Private, bounded records. Write in the scope directory, so a process
//! killed during a write can never leave a partial entry in the active index.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAX_RECORD: u64 = 64 * 1024;
const DIRECTORIES: [&str; 4] = ["locks", "active", "issued", "receipts"];

enum StatePath {
    SharedParent,
    Directory,
    File,
}

fn verify(meta: &fs::Metadata, kind: StatePath) -> Result<()> {
    let safe = match kind {
        // Other Gateway features also use this directory and may have
        // created it as 0755. Only the owner may modify its entries.
        StatePath::SharedParent => meta.is_dir() && meta.mode() & 0o022 == 0,
        StatePath::Directory => meta.is_dir() && meta.mode() & 0o7777 == 0o700,
        StatePath::File => meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600,
    };
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && safe,
        std::io::Error::new(
            ErrorKind::PermissionDenied,
            "unsafe Modal state ownership, permissions or file type"
        )
    );
    Ok(())
}

pub(super) fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn sync(dir: &Path) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?
        .sync_all()
        .context("sync Modal state directory")
}

fn mkdir(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    verify(&path.symlink_metadata()?, StatePath::Directory)
}

fn ensure_dir(path: &Path, create: bool, kind: StatePath) -> Result<bool> {
    if !exists(path)? {
        if !create {
            return Ok(false);
        }
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            result => result?,
        }
        sync(path.parent().context("missing Modal state parent")?)?;
    }
    verify(&path.symlink_metadata()?, kind)?;
    Ok(true)
}

pub(super) fn layout(dir: &Path, create: bool) -> Result<bool> {
    let version = dir.parent().unwrap();
    let modal = version.parent().unwrap();
    let state = modal.parent().unwrap();
    // Aggregate operations in a container-only profile should not create
    // or impose Modal policy on an unused local state tree.
    if !create && !exists(modal)? {
        return Ok(false);
    }
    if create {
        let parent = state.parent().context("invalid Modal state root")?;
        let mut missing = Vec::new();
        for path in parent.ancestors() {
            if exists(path)? {
                break;
            }
            missing.push(path);
        }
        // Sync each new ancestor too. Syncing the scope alone cannot make
        // the first reservation durable under a brand new XDG state root.
        for path in missing.into_iter().rev() {
            ensure_dir(path, true, StatePath::Directory)?;
        }
    }
    if !ensure_dir(state, create, StatePath::SharedParent)?
        || !ensure_dir(modal, create, StatePath::Directory)?
        || !ensure_dir(version, create, StatePath::Directory)?
    {
        return Ok(false);
    }
    if !exists(dir)? {
        if !create {
            return Ok(false);
        }
        // Install the namespace complete with its stable metadata lock in
        // one rename. Recovery never creates an absent child of this tree.
        let staging = version.join(format!(".new-{}", crate::random::random_hex(16)?));
        mkdir(&staging)?;
        let result = (|| -> Result<()> {
            for name in DIRECTORIES {
                mkdir(&staging.join(name))?;
            }
            create_lock(&staging.join("metadata.lock"))?;
            match fs::rename(&staging, dir) {
                Ok(()) => sync(version),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        })();
        if staging.exists() {
            let _ = fs::remove_file(staging.join("metadata.lock"));
            for name in DIRECTORIES {
                let _ = fs::remove_dir(staging.join(name));
            }
            let _ = fs::remove_dir(&staging);
        }
        result?;
    }
    verify(&dir.symlink_metadata()?, StatePath::Directory)?;
    for name in DIRECTORIES {
        verify(&dir.join(name).symlink_metadata()?, StatePath::Directory)?;
    }
    Ok(true)
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    options
}

fn open(path: &Path, write: bool) -> Result<Option<File>> {
    match options().write(write).open(path) {
        Ok(file) => {
            verify(&file.metadata()?, StatePath::File)?;
            Ok(Some(file))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("open private Modal state"),
    }
}

pub(super) fn open_lock(path: &Path) -> Result<Option<File>> {
    let file = open(path, true)?;
    if let Some(f) = &file {
        ensure!(f.metadata()?.len() <= 1, "invalid Modal lock file");
    }
    Ok(file)
}

pub(super) fn create_lock(path: &Path) -> Result<File> {
    let file = match options().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            return open_lock(path)?.context("Modal lock disappeared");
        }
        Err(e) => return Err(e.into()),
    };
    verify(&file.metadata()?, StatePath::File)?;
    file.sync_all()?;
    sync(path.parent().unwrap())?;
    Ok(file)
}

pub(super) trait Journal: Serialize + DeserializeOwned {
    const VERSION: u32;
}

impl Journal for super::Record {
    const VERSION: u32 = 2;
}

impl Journal for super::Receipt {
    const VERSION: u32 = 1;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    version: u32,
    record: T,
    digest: String,
}

fn encode<T: Journal>(record: &T) -> Result<Vec<u8>> {
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(record)?));
    let data = serde_json::to_vec(&Envelope {
        version: T::VERSION,
        record,
        digest,
    })?;
    ensure!(data.len() as u64 <= MAX_RECORD, "Modal record too large");
    Ok(data)
}

pub(super) fn read<T: Journal>(path: &Path) -> Result<Option<T>> {
    let Some(file) = open(path, false)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX_RECORD, "Modal record too large");
    // Classify an incompatible bundle without interpreting its payload.
    let entry: Envelope<&RawValue> =
        serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("invalid Modal state record"))?;
    ensure!(entry.version == T::VERSION, super::StateVersion);
    let record: T = serde_json::from_str(entry.record.get())
        .map_err(|_| anyhow::anyhow!("invalid Modal state record"))?;
    // A single canonical encoding catches omitted nullable fields and
    // duplicate context keys as well as damage to typed data.
    ensure!(encode(&record)? == data, "corrupt Modal state record");
    Ok(Some(record))
}

pub(super) fn write<T: Journal>(path: &Path, record: &T) -> Result<()> {
    let data = encode(record)?;
    let parent = path.parent().unwrap();
    let scope = parent.parent().unwrap();
    let tmp = scope.join(format!(".write-{}", crate::random::random_hex(16)?));
    let mut file = options().write(true).create_new(true).open(&tmp)?;
    let result = (|| -> Result<()> {
        verify(&file.metadata()?, StatePath::File)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        sync(parent)?;
        sync(scope)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.context("commit Modal state")
}

pub(super) fn remove(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    sync(path.parent().unwrap())
}
