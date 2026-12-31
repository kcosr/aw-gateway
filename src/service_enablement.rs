//! File-only service preferences shared by the supervisor and the unprivileged CLI.
use crate::cli::{ServiceArgs, ServiceCommand};
use crate::unix_account::{PasswdRecord, passwd_by_name};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_SERVICE_CATALOG: &str = "/run/aw-container-agent/services.json";
const MARKER_DIRS: [&str; 3] = [".config", "aw-container-agent", "services"];
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServiceCatalog {
    pub(crate) services: Vec<CatalogService>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogService {
    pub(crate) name: String,
    pub(crate) user: String,
}

impl ServiceCatalog {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        let mut names = HashSet::new();
        for service in &self.services {
            validate_service_name(&service.name)?;
            if service.user.is_empty() || service.user.contains('\0') {
                bail!("service {:?} has an invalid catalog user", service.name);
            }
            if !names.insert(&service.name) {
                bail!("duplicate service {:?} in catalog", service.name);
            }
        }
        Ok(())
    }

    fn read(path: &Path) -> anyhow::Result<Self> {
        // NONBLOCK keeps malformed FIFO catalogs from blocking before their type is checked.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .with_context(|| {
                format!(
                    "cannot read service catalog {}; the agent must publish it first",
                    path.display()
                )
            })?;
        if !file.metadata()?.is_file() {
            bail!("service catalog {} is not a regular file", path.display());
        }
        let mut bytes = Vec::new();
        file.take(MAX_CATALOG_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CATALOG_BYTES {
            bail!("service catalog exceeds {MAX_CATALOG_BYTES} bytes");
        }
        let catalog: Self = serde_json::from_slice(&bytes).context("invalid service catalog")?;
        catalog.validate()?;
        Ok(catalog)
    }
}

pub(crate) fn validate_service_name(name: &str) -> anyhow::Result<()> {
    crate::config::validate_name("service", name)
}

#[derive(Debug, Clone)]
pub(crate) struct UserMarker {
    home: PathBuf,
    uid: u32,
    filename: CString,
    path: PathBuf,
}

impl UserMarker {
    pub(crate) fn new(home: PathBuf, uid: u32, name: &str) -> anyhow::Result<Self> {
        validate_service_name(name)?;
        if !home.is_absolute() {
            bail!("service user home must be absolute");
        }
        let filename = CString::new(format!("{name}.enabled"))?;
        let path = home
            .join(MARKER_DIRS.join("/"))
            .join(format!("{name}.enabled"));
        Ok(Self {
            home,
            uid,
            filename,
            path,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn present(&self) -> anyhow::Result<bool> {
        let Some(dir) = self.directory(false)? else {
            return Ok(false);
        };
        self.inspect(&dir)
    }

    pub(crate) fn enable(&self) -> anyhow::Result<()> {
        self.require_caller()?;
        let dir = self.directory(true)?.expect("creation returns a directory");
        // O_EXCL makes creation atomic and never follows or truncates an existing object.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                self.filename.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd >= 0 {
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists && self.inspect(&dir)? {
            return Ok(());
        }
        Err(error).with_context(|| format!("cannot enable marker {}", self.path.display()))
    }

    pub(crate) fn disable(&self) -> anyhow::Result<()> {
        self.require_caller()?;
        let Some(dir) = self.directory(false)? else {
            return Ok(());
        };
        if !self.inspect(&dir)? {
            return Ok(());
        }
        // unlinkat never follows a replacement symlink, even if another caller races this check.
        let result = unsafe { libc::unlinkat(dir.as_raw_fd(), self.filename.as_ptr(), 0) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        Err(error).with_context(|| format!("cannot disable marker {}", self.path.display()))
    }

    fn require_caller(&self) -> anyhow::Result<()> {
        if unsafe { libc::geteuid() } != self.uid {
            bail!("marker can only be modified by its configured service user");
        }
        Ok(())
    }

    fn inspect(&self, dir: &OwnedFd) -> anyhow::Result<bool> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let result = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                self.filename.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err(error)
                .with_context(|| format!("cannot inspect marker {}", self.path.display()));
        }
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            bail!(
                "marker {} must be a regular file, not a symlink or other file type",
                self.path.display()
            );
        }
        if stat.st_uid != self.uid {
            bail!(
                "marker {} must be owned by service UID {}",
                self.path.display(),
                self.uid
            );
        }
        Ok(true)
    }

    fn directory(&self, create: bool) -> anyhow::Result<Option<OwnedFd>> {
        let home = CString::new(self.home.as_os_str().as_bytes())?;
        let home_fd = unsafe {
            libc::open(
                home.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        let Some(mut dir) = owned_directory(home_fd, false, &self.home)? else {
            return Ok(None);
        };
        for component in MARKER_DIRS {
            let name = CString::new(component)?;
            if create {
                let result = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
                if result != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error).with_context(|| {
                            format!("cannot create marker directory {component}")
                        });
                    }
                }
            }
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let Some(next) = owned_directory(fd, !create, &self.path)? else {
                return Ok(None);
            };
            dir = next;
        }
        Ok(Some(dir))
    }
}

fn owned_directory(fd: i32, missing_ok: bool, path: &Path) -> anyhow::Result<Option<OwnedFd>> {
    if fd >= 0 {
        return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
    }
    let error = std::io::Error::last_os_error();
    if missing_ok && error.kind() == std::io::ErrorKind::NotFound {
        return Ok(None);
    }
    let detail = format!(
        "cannot traverse marker directory for {}: {error}{}",
        path.display(),
        if error.raw_os_error() == Some(libc::ELOOP) {
            " (symlinks are not allowed)"
        } else {
            ""
        }
    );
    Err(error).context(detail)
}

/// Manage saved preferences without loading private agent configuration or contacting the daemon.
pub fn run_service_command(args: ServiceArgs) -> anyhow::Result<()> {
    let catalog = ServiceCatalog::read(&args.catalog)?;
    let uid = unsafe { libc::geteuid() };
    let available = resolve_available_services(
        catalog,
        &args.command,
        uid,
        &mut std::io::stderr().lock(),
        passwd_by_name,
    )?;
    run_for_user(args.command, &available, uid, &mut std::io::stdout().lock())
}

fn resolve_available_services(
    catalog: ServiceCatalog,
    command: &ServiceCommand,
    uid: u32,
    diagnostics: &mut impl Write,
    mut resolve_account: impl FnMut(&str) -> anyhow::Result<PasswdRecord>,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let selected_name = match command {
        ServiceCommand::List => None,
        ServiceCommand::Status { name }
        | ServiceCommand::Enable { name }
        | ServiceCommand::Disable { name } => {
            validate_service_name(name)?;
            Some(name.as_str())
        }
    };
    let mut available = Vec::new();
    for service in catalog.services {
        if selected_name.is_some_and(|selected| selected != service.name) {
            continue;
        }
        let account = match resolve_account(&service.user) {
            Ok(account) => account,
            Err(error) if selected_name.is_none() => {
                writeln!(
                    diagnostics,
                    "Skipping service {:?}: cannot resolve configured user {:?}: {error:#}",
                    service.name, service.user
                )?;
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "cannot resolve configured user {:?} for service {:?}",
                        service.user, service.name
                    )
                });
            }
        };
        if account.uid == uid {
            available.push((service.name, account.home));
        }
    }
    available.sort();
    Ok(available)
}

fn run_for_user(
    command: ServiceCommand,
    available: &[(String, PathBuf)],
    uid: u32,
    output: &mut impl Write,
) -> anyhow::Result<()> {
    let name = match &command {
        ServiceCommand::List => {
            writeln!(output, "Saved preferences (not process status):")?;
            for (name, home) in available {
                let marker = UserMarker::new(home.to_owned(), uid, name)?;
                let preference = match marker.present() {
                    Ok(true) => "enabled".to_owned(),
                    Ok(false) => "disabled".to_owned(),
                    Err(error) => format!("invalid: {error:#}"),
                };
                writeln!(output, "{name}\t{preference}")?;
            }
            return Ok(());
        }
        ServiceCommand::Status { name }
        | ServiceCommand::Enable { name }
        | ServiceCommand::Disable { name } => name,
    };
    validate_service_name(name)?;
    let Some((_, home)) = available
        .iter()
        .find(|(available_name, _)| available_name == name)
    else {
        bail!(
            "service {name:?} is not available for this user; use 'service list' to see available services"
        );
    };
    let marker = UserMarker::new(home.to_owned(), uid, name)?;
    match &command {
        ServiceCommand::Enable { .. } => {
            marker.enable()?;
            writeln!(
                output,
                "{name}: enablement preference saved. The running agent will detect it within approximately 30 seconds; dependencies may delay startup."
            )?;
        }
        ServiceCommand::Disable { .. } => {
            marker.disable()?;
            writeln!(
                output,
                "{name}: disablement preference saved. The running agent will detect it within approximately 30 seconds, then gracefully stop the service."
            )?;
        }
        ServiceCommand::Status { .. } => {
            writeln!(
                output,
                "{name}: {} (saved preference, not process status; {})",
                if marker.present()? {
                    "enabled"
                } else {
                    "disabled"
                },
                marker.path().display()
            )?;
        }
        ServiceCommand::List => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn fixture() -> (tempfile::TempDir, UserMarker) {
        let home = tempfile::tempdir().unwrap();
        let marker =
            UserMarker::new(home.path().to_owned(), unsafe { libc::geteuid() }, "worker").unwrap();
        (home, marker)
    }

    #[test]
    fn preference_round_trip_is_idempotent_and_restrictive() {
        let (_home, marker) = fixture();
        assert!(!marker.present().unwrap());
        marker.disable().unwrap();
        marker.enable().unwrap();
        let before = std::fs::metadata(marker.path()).unwrap();
        assert_eq!(before.mode() & 0o777, 0o600);
        assert_eq!(before.len(), 0);
        marker.enable().unwrap();
        assert_eq!(
            std::fs::metadata(marker.path()).unwrap().ino(),
            before.ino()
        );
        assert!(marker.present().unwrap());
        marker.disable().unwrap();
        marker.disable().unwrap();
        assert!(!marker.present().unwrap());
    }

    #[test]
    fn marker_contents_are_never_interpreted() {
        let (_home, marker) = fixture();
        marker.enable().unwrap();
        std::fs::write(marker.path(), b"false\n arbitrary commands are inert").unwrap();
        std::fs::set_permissions(marker.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(marker.present().unwrap());
        marker.disable().unwrap();
    }

    #[test]
    fn unsafe_names_and_relative_homes_are_rejected() {
        for name in [
            "",
            ".",
            "..",
            "../worker",
            "/worker",
            "a/b",
            "-flag",
            ".hidden",
            "a b",
            "a\0b",
            "é",
        ] {
            assert!(
                UserMarker::new(PathBuf::from("/home/user"), 123, name).is_err(),
                "{name:?}"
            );
        }
        for name in ["worker", "_worker", "a.b-3_4"] {
            assert!(UserMarker::new(PathBuf::from("/home/user"), 123, name).is_ok());
        }
        assert!(UserMarker::new(PathBuf::from("relative"), 123, "worker").is_err());
    }

    #[test]
    fn final_symlink_and_nonregular_markers_are_rejected_without_modification() {
        let (home, marker) = fixture();
        marker.enable().unwrap();
        marker.disable().unwrap();
        let target = home.path().join("target");
        std::fs::write(&target, "preserve me").unwrap();
        symlink(&target, marker.path()).unwrap();
        assert!(marker.present().is_err());
        assert!(marker.enable().is_err());
        assert!(marker.disable().is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "preserve me");
        std::fs::remove_file(marker.path()).unwrap();
        std::fs::create_dir(marker.path()).unwrap();
        assert!(marker.present().is_err());
        assert!(marker.disable().is_err());
        std::fs::remove_dir(marker.path()).unwrap();
        let path = CString::new(marker.path().as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(marker.present().is_err());
        assert!(marker.enable().is_err());
        assert!(marker.disable().is_err());
    }

    #[test]
    fn missing_home_reports_actual_io_error_in_status_text() {
        let home_parent = tempfile::tempdir().unwrap();
        let missing_home = home_parent.path().join("missing-home");
        let marker =
            UserMarker::new(missing_home.clone(), unsafe { libc::geteuid() }, "worker").unwrap();
        for result in [
            marker.present().map(|_| ()),
            marker.enable(),
            marker.disable(),
        ] {
            let error = result.unwrap_err();
            let text = error.to_string();
            assert!(text.contains(&missing_home.display().to_string()));
            assert!(text.contains(&std::io::Error::from_raw_os_error(libc::ENOENT).to_string()));
            assert!(!text.contains("symlinks"));
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::ENOENT)
            );
        }
    }

    #[test]
    fn nondirectory_parent_reports_actual_io_error_without_claiming_symlink() {
        let (home, marker) = fixture();
        std::fs::write(home.path().join(".config"), "regular file").unwrap();
        for result in [
            marker.present().map(|_| ()),
            marker.enable(),
            marker.disable(),
        ] {
            let error = result.unwrap_err();
            let text = error.to_string();
            assert!(text.contains(&marker.path().display().to_string()));
            assert!(text.contains(&std::io::Error::from_raw_os_error(libc::ENOTDIR).to_string()));
            assert!(!text.contains("symlinks"));
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::ENOTDIR)
            );
        }
    }

    #[test]
    fn symlink_in_any_parent_is_rejected() {
        for depth in 0..MARKER_DIRS.len() {
            let (home, marker) = fixture();
            let outside = tempfile::tempdir().unwrap();
            let mut parent = home.path().to_owned();
            for component in &MARKER_DIRS[..depth] {
                parent.push(component);
                std::fs::create_dir(&parent).unwrap();
            }
            symlink(outside.path(), parent.join(MARKER_DIRS[depth])).unwrap();
            assert!(marker.present().is_err());
            assert!(marker.enable().is_err());
            assert!(marker.disable().is_err());
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn marker_uid_must_match_configured_user() {
        let (home, marker) = fixture();
        marker.enable().unwrap();
        let other_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        let other = UserMarker::new(home.path().to_owned(), other_uid, "worker").unwrap();
        assert!(
            other
                .present()
                .unwrap_err()
                .to_string()
                .contains("must be owned")
        );
        assert!(other.enable().is_err());
        assert!(other.disable().is_err());
        assert!(marker.present().unwrap());
    }

    #[test]
    fn command_checks_catalog_before_creating_any_directory() {
        let (home, _marker) = fixture();
        let mut output = Vec::new();
        let result = run_for_user(
            ServiceCommand::Enable {
                name: "typo".into(),
            },
            &[("worker".into(), home.path().to_owned())],
            unsafe { libc::geteuid() },
            &mut output,
        );
        assert!(result.unwrap_err().to_string().contains("not available"));
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[test]
    fn command_list_uses_catalog_and_status_is_saved_preference() {
        let (home, marker) = fixture();
        let names = vec![("worker".to_owned(), home.path().to_owned())];
        let uid = unsafe { libc::geteuid() };
        let mut output = Vec::new();
        run_for_user(ServiceCommand::List, &names, uid, &mut output).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("worker\tdisabled")
        );
        let mut output = Vec::new();
        run_for_user(
            ServiceCommand::Enable {
                name: "worker".into(),
            },
            &names,
            uid,
            &mut output,
        )
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("approximately 30 seconds")
        );
        assert!(marker.present().unwrap());
        let mut output = Vec::new();
        run_for_user(
            ServiceCommand::Status {
                name: "worker".into(),
            },
            &names,
            uid,
            &mut output,
        )
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("enabled (saved preference, not process status")
        );
        run_for_user(
            ServiceCommand::Disable {
                name: "worker".into(),
            },
            &names,
            uid,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!marker.present().unwrap());
        UserMarker::new(home.path().to_owned(), uid, "stale")
            .unwrap()
            .enable()
            .unwrap();
        let mut output = Vec::new();
        run_for_user(ServiceCommand::List, &names, uid, &mut output).unwrap();
        assert!(!String::from_utf8(output).unwrap().contains("stale"));
    }

    #[test]
    fn command_uses_each_catalog_services_resolved_home() {
        let first_home = tempfile::tempdir().unwrap();
        let alias_home = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::geteuid() };
        let available = vec![
            ("first".to_owned(), first_home.path().to_owned()),
            ("alias".to_owned(), alias_home.path().to_owned()),
        ];
        run_for_user(
            ServiceCommand::Enable {
                name: "alias".into(),
            },
            &available,
            uid,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(
            UserMarker::new(alias_home.path().to_owned(), uid, "alias")
                .unwrap()
                .present()
                .unwrap()
        );
        assert!(
            !UserMarker::new(first_home.path().to_owned(), uid, "alias")
                .unwrap()
                .present()
                .unwrap()
        );
    }

    #[test]
    fn catalog_rejects_symlinks_fifos_and_oversized_input() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("catalog.json");
        let target = temp.path().join("real.json");
        std::fs::write(&target, r#"{"services":[]}"#).unwrap();
        symlink(&target, &path).unwrap();
        assert!(ServiceCatalog::read(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(ServiceCatalog::read(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, vec![b' '; (MAX_CATALOG_BYTES + 1) as usize]).unwrap();
        assert!(
            ServiceCatalog::read(&path)
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
    }

    #[test]
    fn unavailable_accounts_do_not_block_other_services() {
        let catalog = || ServiceCatalog {
            services: vec![
                CatalogService {
                    name: "broken".into(),
                    user: "missing".into(),
                },
                CatalogService {
                    name: "healthy".into(),
                    user: "user".into(),
                },
                CatalogService {
                    name: "someone-elses".into(),
                    user: "other-user".into(),
                },
            ],
        };
        let account = |name: &str| -> anyhow::Result<PasswdRecord> {
            if name == "missing" {
                bail!("account no longer exists");
            }
            Ok(PasswdRecord {
                uid: if name == "user" { 123 } else { 456 },
                gid: 123,
                name: name.into(),
                home: PathBuf::from("/home/user"),
            })
        };
        let mut diagnostics = Vec::new();
        let available = resolve_available_services(
            catalog(),
            &ServiceCommand::List,
            123,
            &mut diagnostics,
            account,
        )
        .unwrap();
        assert_eq!(
            available,
            vec![("healthy".into(), PathBuf::from("/home/user"))]
        );
        let diagnostic = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostic.contains("Skipping service \"broken\""));
        assert!(diagnostic.contains("account no longer exists"));
        let mut resolved = Vec::new();
        let selected = ServiceCommand::Enable {
            name: "healthy".into(),
        };
        let available =
            resolve_available_services(catalog(), &selected, 123, &mut Vec::new(), |name| {
                resolved.push(name.to_owned());
                account(name)
            })
            .unwrap();
        assert_eq!(resolved, vec!["user"]);
        assert_eq!(available.len(), 1);
        let unknown = ServiceCommand::Status {
            name: "typo".into(),
        };
        assert!(
            resolve_available_services(catalog(), &unknown, 123, &mut Vec::new(), |_| panic!(
                "unknown services must not resolve any accounts"
            ))
            .unwrap()
            .is_empty()
        );
        let broken = ServiceCommand::Disable {
            name: "broken".into(),
        };
        let error = resolve_available_services(catalog(), &broken, 123, &mut Vec::new(), account)
            .unwrap_err();
        assert!(format!("{error:#}").contains("account no longer exists"));
    }

    #[test]
    fn catalog_rejects_duplicate_unsafe_and_unknown_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("catalog.json");
        for content in [
            r#"{"services":[{"name":"worker","user":"user"},{"name":"worker","user":"other"}]}"#,
            r#"{"services":[{"name":"../worker","user":"user"}]}"#,
            r#"{"services":[{"name":"worker","user":"user","command":["danger"]}]}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(ServiceCatalog::read(&path).is_err());
        }
        std::fs::write(&path, r#"{"services":[{"name":"worker","user":"user"}]}"#).unwrap();
        assert_eq!(ServiceCatalog::read(&path).unwrap().services.len(), 1);
    }
}
