//! Preflight the complete upload before starting a guest. Keep only basenames
//! and metadata, then reopen each component relative to its verified parent.
use super::{
    MAGIC, MAX_BYTES, MAX_ENTRIES, MAX_PATH, filters::Rules, receive::open_at, validate_relative,
};
use anyhow::{Context, Result, ensure};
use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const HEADER: usize = 1 + 4 + 8 + 8;
const CHUNK: usize = 256 * 1024;
const CHANGED: &str = "copy source changed during transfer";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Snapshot {
    device: libc::dev_t,
    inode: libc::ino_t,
    mode: libc::mode_t,
    size: libc::off_t,
    modified: i128,
    changed: i128,
}

impl Snapshot {
    // Inspect a name without following it, or the open descriptor itself.
    fn read(fd: RawFd, name: Option<&CStr>) -> Result<Self> {
        let snapshot = Self::metadata(fd, name)?;
        ensure!(
            matches!(snapshot.mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR),
            "copy source must contain only regular files and directories"
        );
        Ok(snapshot)
    }

    fn metadata(fd: RawFd, name: Option<&CStr>) -> Result<Self> {
        let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: info is writable and any name lives through the call.
        let rc = unsafe {
            match name {
                Some(name) => libc::fstatat(
                    fd,
                    name.as_ptr(),
                    info.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                ),
                None => libc::fstat(fd, info.as_mut_ptr()),
            }
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("inspect copy source");
        }
        // SAFETY: stat initialized the structure on success.
        let s = unsafe { info.assume_init() };
        Ok(Self {
            device: s.st_dev,
            inode: s.st_ino,
            mode: s.st_mode,
            size: s.st_size,
            modified: i128::from(s.st_mtime) * 1_000_000_000 + i128::from(s.st_mtime_nsec),
            changed: i128::from(s.st_ctime) * 1_000_000_000 + i128::from(s.st_ctime_nsec),
        })
    }

    fn directory(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    fn payload(self) -> Result<(u8, u64, u64)> {
        if self.directory() {
            return Ok((b'D', 0, 0));
        }
        let size = u64::try_from(self.size).context("invalid copy source size")?;
        let mtime = i64::try_from(self.modified.max(0)).context("copy timestamp out of range")?;
        let kind = if self.mode & libc::S_IXUSR != 0 {
            b'X'
        } else {
            b'F'
        };
        Ok((kind, size, mtime as u64))
    }

    fn check(self, file: &File) -> Result<()> {
        ensure!(self == Self::read(file.as_raw_fd(), None)?, CHANGED);
        Ok(())
    }
}

fn inspect(parent: Option<&File>, name: &CStr) -> Result<Snapshot> {
    Snapshot::read(
        parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
        Some(name),
    )
}

fn open(parent: Option<&File>, name: &CStr, snapshot: Snapshot) -> Result<File> {
    let mut flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    if snapshot.directory() {
        flags |= libc::O_DIRECTORY;
    }
    let file = match parent {
        Some(dir) => open_at(dir, name, flags),
        // The caller has checked the selected root's ancestors. No component
        // below that parent may be a link, including the selected leaf.
        None => OpenOptions::new()
            .read(true)
            .custom_flags(flags | libc::O_NOFOLLOW)
            .open(OsStr::from_bytes(name.to_bytes())),
    }
    .context("open copy source without following links")?;
    snapshot.check(&file)?;
    Ok(file)
}

// Ignore files share the source scanner's no-follow, descriptor-relative
// identity checks. Bound even a growing file before decoding any patterns.
pub(super) fn control(name: &CStr, limit: usize) -> Result<String> {
    read_control(None, name, limit, inspect(None, name)?)
}

fn read_control(
    parent: Option<&File>,
    name: &CStr,
    limit: usize,
    snapshot: Snapshot,
) -> Result<String> {
    ensure!(!snapshot.directory(), "expected regular exclusion file");
    let size = usize::try_from(snapshot.size)?;
    ensure!(size <= limit, "exclusion file exceeds byte limit");
    let file = open(parent, name, snapshot)?;
    let mut text = String::new();
    (&file)
        .take(size as u64 + 1)
        .read_to_string(&mut text)
        .context("read UTF-8 exclusion file")?;
    ensure!(text.len() == size, CHANGED);
    snapshot.check(&file)?;
    ensure!(snapshot == inspect(parent, name)?, CHANGED);
    Ok(text)
}

fn git_root(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        match ancestor.join(".git").symlink_metadata() {
            Ok(_) => {
                ensure!(
                    ancestor == path,
                    "--gitignore requires the worktree root. Copy that root or use explicit --exclude rules"
                );
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).context("inspect worktree boundary"),
        }
    }
    Ok(())
}

struct Selection {
    rules: Rules,
    inspected: usize,
    git_bytes: usize,
    git_lines: usize,
    git_stack: Vec<(usize, Gitignore)>,
}

impl Selection {
    fn enter(&mut self, dir: &File, prefix: usize) -> Result<Option<Snapshot>> {
        if !self.rules.git {
            return Ok(None);
        }
        let snapshot = match inspect(Some(dir), c".gitignore") {
            Ok(result) => result,
            Err(e)
                if e.root_cause()
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.context("read .gitignore")),
        };
        let text = read_control(
            Some(dir),
            c".gitignore",
            self.git_bytes.min(65536),
            snapshot,
        )
        .context("read .gitignore")?;
        self.git_bytes -= text.len();
        let mut builder = GitignoreBuilder::new(".");
        for (i, line) in text
            .strip_prefix('\u{feff}')
            .unwrap_or(&text)
            .lines()
            .enumerate()
        {
            self.git_lines = self
                .git_lines
                .checked_sub(1)
                .context("too many .gitignore lines")?;
            builder
                .add_line(None, line)
                .map_err(|_| anyhow::anyhow!("invalid .gitignore line {}", i + 1))?;
        }
        let matcher = builder
            .build()
            .map_err(|_| anyhow::anyhow!("invalid .gitignore rules"))?;
        if !matcher.is_empty() {
            self.git_stack.push((prefix, matcher));
        }
        Ok(Some(snapshot))
    }

    fn keep(
        &mut self,
        dir: &File,
        name: &CStr,
        kind: u8,
        path: &mut String,
        depth: usize,
    ) -> Result<bool> {
        self.inspected += 1;
        ensure!(
            self.inspected <= 1_000_000,
            "copy exceeds inspected entry limit"
        );
        let prefix = path.len();
        if prefix != 0 {
            path.push('/');
        }
        let leaf = name.to_str().context("invalid UTF-8 in copy source")?;
        validate_leaf(leaf, path.len(), depth)?;
        path.push_str(leaf);
        let mut keep = !(self.rules.excludes(path) || self.rules.git && name == c".git");
        let directory_match = keep && self.rules.excludes_directory(path);
        if keep && (directory_match || !self.git_stack.is_empty()) {
            let directory = match kind {
                libc::DT_UNKNOWN => Snapshot::metadata(dir.as_raw_fd(), Some(name))?.directory(),
                libc::DT_DIR => true,
                _ => false,
            };
            if directory && directory_match {
                keep = false;
            } else {
                for (start, git) in self.git_stack.iter().rev() {
                    match git.matched(&path[*start..], directory) {
                        Match::None => continue,
                        Match::Ignore(_) => keep = false,
                        Match::Whitelist(_) => {}
                    }
                    break;
                }
            }
        }
        path.truncate(prefix);
        Ok(keep)
    }
}

// Enumerate the open directory, never a second lookup of a multi-part path.
// The stream owns the duplicated descriptor even on early returns.
struct Directory(*mut libc::DIR);

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: this object owns one successful fdopendir call.
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn children(
    dir: &File,
    remaining: &mut usize,
    mut keep: impl FnMut(&CStr, u8) -> Result<bool>,
) -> Result<Vec<CString>> {
    let fd = dir.try_clone()?.into_raw_fd();
    // SAFETY: fd is an owned, open directory descriptor.
    let ptr = unsafe { libc::fdopendir(fd) };
    if ptr.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir transfers ownership only on success.
        drop(unsafe { File::from_raw_fd(fd) });
        return Err(error).context("open copy directory stream");
    }
    let stream = Directory(ptr);
    let mut names = Vec::new();
    loop {
        // POSIX readdir returns NULL for both EOF and a failed read. Clear
        // thread-local errno before every call to distinguish the two.
        // SAFETY: stream is live and exclusively owned on this thread.
        let item = unsafe {
            #[cfg(target_os = "linux")]
            {
                *libc::__errno_location() = 0;
            }
            #[cfg(target_os = "macos")]
            {
                *libc::__error() = 0;
            }
            libc::readdir(stream.0)
        };
        if item.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                return Err(error).context("read copy directory");
            }
            break;
        }
        // SAFETY: readdir provides a NUL-terminated name until its next call.
        let name = unsafe { CStr::from_ptr(std::ptr::addr_of!((*item).d_name).cast()) };
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        // SAFETY: readdir's entry is still current.
        if !keep(name, unsafe { (*item).d_type })? {
            continue;
        }
        // Count pending siblings too. No directory can allocate an unbounded
        // list before the entry limit is applied.
        *remaining = remaining
            .checked_sub(1)
            .context("copy exceeds entry limit")?;
        ensure!(name.to_bytes().len() <= 255, "copy component too long");
        names.push(name.to_owned());
    }
    names.sort_unstable();
    ensure!(names.windows(2).all(|w| w[0] != w[1]), CHANGED);
    Ok(names)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn children(
    _: &File,
    _: &mut usize,
    _: impl FnMut(&CStr, u8) -> Result<bool>,
) -> Result<Vec<CString>> {
    anyhow::bail!("copy directory traversal is unsupported on this platform")
}

// Ancestors were validated when they entered the traversal. Each leaf
// comes from readdir, so it cannot contain a separator.
fn validate_leaf(name: &str, prefix: usize, depth: usize) -> Result<()> {
    ensure!(
        depth < 128 && prefix + name.len() <= MAX_PATH,
        "copy source path too long"
    );
    validate_relative(name)
}

struct Entry {
    name: CString,
    snapshot: Snapshot,
    children: usize,
}

pub(super) struct Source(Vec<Entry>);

struct Scan {
    entries: Vec<Entry>,
    remaining_entries: usize,
    remaining_bytes: u64,
    selection: Option<Selection>,
}

impl Scan {
    fn visit(
        &mut self,
        parent: Option<&File>,
        name: CString,
        path: &mut String,
        expected: Option<Snapshot>,
        depth: usize,
    ) -> Result<()> {
        let snapshot = inspect(parent, &name)?;
        ensure!(expected.is_none_or(|x| x == snapshot), CHANGED);
        if parent.is_none() && self.selection.is_some() {
            ensure!(
                snapshot.directory(),
                "copy exclusions require a directory source"
            );
            if self.selection.as_ref().is_some_and(|sel| sel.rules.git) {
                git_root(Path::new(OsStr::from_bytes(name.to_bytes())))?;
            }
        }
        let (_, size, _) = snapshot.payload()?;
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub((HEADER + path.len()) as u64)
            .and_then(|left| left.checked_sub(size))
            .context("copy exceeds decoded byte limit")?;
        let file = open(parent, &name, snapshot)?;
        let prefix = path.len();
        let mut ignore_file = None;
        let mut stack_len = 0;
        let names = if !snapshot.directory() {
            Vec::new()
        } else if let Some(selection) = &mut self.selection {
            stack_len = selection.git_stack.len();
            ignore_file = selection.enter(&file, prefix + usize::from(prefix > 0))?;
            children(&file, &mut self.remaining_entries, |name, kind| {
                selection.keep(&file, name, kind, path, depth)
            })?
        } else {
            children(&file, &mut self.remaining_entries, |_, _| Ok(true))?
        };
        self.entries.push(Entry {
            name,
            snapshot,
            children: names.len(),
        });
        for child in names {
            if prefix > 0 {
                path.push('/');
            }
            let leaf = child.to_str().context("invalid UTF-8 in copy source")?;
            if self.selection.is_none() {
                validate_leaf(leaf, path.len(), depth)?;
            }
            path.push_str(leaf);
            let expected = if child.as_c_str() == c".gitignore" {
                ignore_file
            } else {
                None
            };
            self.visit(Some(&file), child, path, expected, depth + 1)?;
            path.truncate(prefix);
        }
        if snapshot.directory()
            && let Some(selection) = &mut self.selection
        {
            selection.git_stack.truncate(stack_len);
        }
        snapshot.check(&file)
    }
}

fn scan_with_rules(
    path: &Path,
    entries: usize,
    bytes: u64,
    rules: Option<Rules>,
) -> Result<Source> {
    let leaf = path.file_name().context("copy source needs a basename")?;
    // Strip a trailing separator even on a directory. Otherwise POSIX
    // resolves a symlink before applying O_NOFOLLOW to the final component.
    let root = CString::new(path.with_file_name(leaf).as_os_str().as_bytes())?;
    let mut scan = Scan {
        selection: rules.map(|rules| Selection {
            rules,
            inspected: 0,
            git_bytes: 1024 * 1024,
            git_lines: 16384,
            git_stack: Vec::new(),
        }),
        entries: Vec::new(),
        remaining_entries: entries.checked_sub(1).context("copy exceeds entry limit")?,
        remaining_bytes: bytes
            .checked_sub((MAGIC.len() + 1 + 32) as u64)
            .context("copy exceeds decoded byte limit")?,
    };
    scan.visit(None, root, &mut String::new(), None, 0)?;
    Ok(Source(scan.entries))
}

pub(super) fn scan_filtered(path: &Path, rules: Option<Rules>) -> Result<Source> {
    scan_with_rules(path, MAX_ENTRIES, MAX_BYTES, rules)
}

#[cfg(test)]
fn scan_with_limits(path: &Path, entries: usize, bytes: u64) -> Result<Source> {
    scan_with_rules(path, entries, bytes, None)
}

#[cfg(test)]
pub(super) fn scan(path: &Path) -> Result<Source> {
    scan_with_limits(path, MAX_ENTRIES, MAX_BYTES)
}

struct Wire<'a, W> {
    output: &'a mut W,
    hash: Sha256,
}

impl<W: Write> Wire<'_, W> {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.output.write_all(data)?;
        self.hash.update(data);
        Ok(())
    }

    fn visit(
        &mut self,
        entries: &mut std::vec::IntoIter<Entry>,
        parent: Option<&File>,
        path: &mut Vec<u8>,
        buf: &mut [u8],
    ) -> Result<()> {
        let Entry {
            name,
            snapshot,
            children,
        } = entries.next().context("missing copy entry")?;
        ensure!(snapshot == inspect(parent, &name)?, CHANGED);
        let mut file = open(parent, &name, snapshot)?;
        let prefix = path.len();
        if parent.is_some() {
            if prefix > 0 {
                path.push(b'/');
            }
            path.extend_from_slice(name.to_bytes());
        }
        let (kind, size, mtime) = snapshot.payload()?;
        let mut header = [0; HEADER];
        header[0] = kind;
        header[1..5].copy_from_slice(&(path.len() as u32).to_be_bytes());
        header[5..13].copy_from_slice(&size.to_be_bytes());
        header[13..].copy_from_slice(&mtime.to_be_bytes());
        self.write(&header)?;
        self.write(path)?;
        if snapshot.directory() {
            for _ in 0..children {
                self.visit(entries, Some(&file), path, buf)?;
            }
        } else {
            let mut left = size;
            while left > 0 {
                let count = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..count])
                    .context("read copy source")?;
                self.write(&buf[..count])?;
                left -= count as u64;
            }
            ensure!(file.read(&mut [0])? == 0, CHANGED);
        }
        path.truncate(prefix);
        snapshot.check(&file)?;
        ensure!(snapshot == inspect(parent, &name)?, CHANGED);
        Ok(())
    }
}

pub(super) fn send(source: Source, output: &mut impl Write) -> Result<[u8; 32]> {
    let mut wire = Wire {
        output,
        hash: Sha256::new(),
    };
    let mut entries = source.0.into_iter();
    wire.write(MAGIC)?;
    wire.visit(
        &mut entries,
        None,
        &mut Vec::with_capacity(MAX_PATH),
        &mut vec![0; CHUNK],
    )?;
    ensure!(entries.len() == 0, "unexpected copy entry");
    wire.write(b"E")?;
    let digest: [u8; 32] = wire.hash.finalize().into();
    wire.output.write_all(&digest)?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, UNIX_EPOCH};

    fn record(bytes: &mut Vec<u8>, kind: u8, path: &str, content: &[u8], mtime: u64) {
        bytes.push(kind);
        bytes.extend((path.len() as u32).to_be_bytes());
        bytes.extend((content.len() as u64).to_be_bytes());
        bytes.extend(mtime.to_be_bytes());
        bytes.extend(path.as_bytes());
        bytes.extend(content);
    }

    fn assert_wire(path: &Path, mut expected: Vec<u8>) -> Result<()> {
        expected.push(b'E');
        let digest: [u8; 32] = Sha256::digest(&expected).into();
        expected.extend(digest);
        let mut actual = Vec::new();
        assert_eq!(send(scan(path)?, &mut actual)?, digest);
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn binary_file_root_uses_only_owner_execute_and_exact_mtime() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("not sent");
        let data = b"\0\xffpayload";
        fs::write(&path, data)?;
        let file = File::open(&path)?;
        file.set_permissions(Permissions::from_mode(0o611))?;
        file.set_modified(UNIX_EPOCH + Duration::new(1_680_000_000, 735_228_105))?;
        let mtime = file
            .metadata()?
            .modified()?
            .duration_since(UNIX_EPOCH)?
            .as_nanos();
        let mut bytes = b"AWCP1".to_vec();
        record(&mut bytes, b'F', "", data, mtime as u64);
        assert_wire(&path, bytes)
    }

    #[test]
    fn directories_precede_children_and_hard_links_are_independent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("a"))?;
        fs::create_dir(root.join("empty"))?;
        let path = root.join("a/工具");
        fs::write(&path, b"data")?;
        fs::hard_link(&path, root.join("b"))?;
        let file = File::open(&path)?;
        file.set_permissions(Permissions::from_mode(0o700))?;
        file.set_modified(UNIX_EPOCH)?;
        let mut bytes = b"AWCP1".to_vec();
        record(&mut bytes, b'D', "", b"", 0);
        record(&mut bytes, b'D', "a", b"", 0);
        record(&mut bytes, b'X', "a/工具", b"data", 0);
        record(&mut bytes, b'X', "b", b"data", 0);
        record(&mut bytes, b'D', "empty", b"", 0);
        assert_wire(root, bytes)
    }

    #[test]
    fn timestamp_bounds() -> Result<()> {
        let file = tempfile::tempfile()?;
        let mut snapshot = Snapshot::read(file.as_raw_fd(), None)?;
        snapshot.modified = -1;
        assert_eq!(snapshot.payload()?.2, 0);
        snapshot.modified = i128::from(i64::MAX);
        assert_eq!(snapshot.payload()?.2, i64::MAX as u64);
        snapshot.modified += 1;
        assert!(snapshot.payload().is_err());
        Ok(())
    }

    #[test]
    fn entire_wire_and_pending_siblings_count_toward_preflight_limits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("a"))?;
        fs::write(root.join("a/b"), b"data")?;
        fs::write(root.join("c"), b"")?;
        let exact = 5 + 4 * 21 + 1 + 3 + 4 + 1 + 1 + 32;
        let mut bytes = Vec::new();
        send(scan_with_limits(root, 4, exact)?, &mut bytes)?;
        assert_eq!(bytes.len() as u64, exact);
        assert!(scan_with_limits(root, 3, exact).is_err());
        assert!(scan_with_limits(root, 4, exact - 1).is_err());
        Ok(())
    }

    #[test]
    fn deepest_supported_tree_sends_but_a_deeper_one_fails_preflight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut current = dir.path().to_owned();
        for _ in 0..128 {
            current.push("d");
            fs::create_dir(&current)?;
        }
        send(scan(dir.path())?, &mut io::sink())?;
        fs::write(current.join("too-deep"), b"")?;
        assert!(scan(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_links_and_special_files_during_scan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("link");
        symlink(dir.path(), &link)?;
        assert!(scan(&link).is_err());
        assert!(scan(&link.join("")).is_err());
        assert!(scan(dir.path()).is_err());
        fs::remove_file(&link)?;
        let fifo = CString::new(link.as_os_str().as_bytes())?;
        // SAFETY: the temporary path is NUL terminated and valid for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(scan(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn invalid_descendant_fails_before_transferring_any_files() -> Result<()> {
        for name in [b"z\xff".as_slice(), b"z\\bad", b"z\nbad", b".aw-gateway"] {
            let dir = tempfile::tempdir()?;
            fs::write(dir.path().join("a"), b"ok")?;
            fs::write(dir.path().join(OsStr::from_bytes(name)), b"bad")?;
            assert!(scan(dir.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn replaced_directory_and_same_size_changed_file_are_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        let path = root.join("file");
        fs::create_dir(&root)?;
        fs::write(&path, b"old")?;
        let source = scan(&root)?;
        fs::write(&path, b"new")?;
        File::open(&path)?.set_modified(UNIX_EPOCH)?;
        assert!(send(source, &mut io::sink()).is_err());

        let source = scan(&root)?;
        let moved = dir.path().join("moved");
        fs::rename(&root, &moved)?;
        symlink(&moved, &root)?;
        assert!(send(source, &mut io::sink()).is_err());
        Ok(())
    }

    #[test]
    fn mutations_during_read_prevent_a_complete_stream() -> Result<()> {
        struct Resize {
            file: File,
            new_size: u64,
            changed: bool,
        }
        impl Write for Resize {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.len() == CHUNK && !self.changed {
                    self.file.set_len(self.new_size)?;
                    self.changed = true;
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for size in [0, 2 * CHUNK as u64 + 1] {
            let file = tempfile::NamedTempFile::new()?;
            file.as_file().set_len(2 * CHUNK as u64)?;
            let mut sink = Resize {
                file: file.reopen()?,
                new_size: size,
                changed: false,
            };
            assert!(send(scan(file.path())?, &mut sink).is_err());
            assert!(sink.changed);
        }
        Ok(())
    }
}
