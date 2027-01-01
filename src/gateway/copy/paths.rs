use super::{CopyArgs, GUEST, GatewayConfig, MAX_PATH, Runtime, RuntimeContext, validate_relative};
use crate::{config::validate_name, paths::UserContext};
use anyhow::{Context, Result, bail, ensure};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) struct Plan {
    pub target: String,
    pub host: PathBuf,
    #[cfg_attr(not(feature = "peer"), allow(dead_code))]
    pub(super) guest: String,
    #[cfg_attr(not(feature = "peer"), allow(dead_code))]
    pub(super) basename: String,
    pub upload: bool,
    pub rule_files: Vec<PathBuf>,
    pub filtered: bool,
}

fn remote(value: &str) -> Result<Option<(&str, &str)>> {
    ensure!(
        !value.is_empty() && value != "-",
        "cp requires two named paths"
    );
    let Some((target, path)) = value.split_once(':') else {
        return Ok(None);
    };
    if target.contains('/') {
        return Ok(None);
    }
    validate_name("copy target", target)?;
    ensure!(
        path.starts_with('/') && path.len() <= MAX_PATH && !path.contains("//"),
        "use TARGET:/absolute/path or ./name:part for a local path"
    );
    if path != "/" {
        validate_relative(path[1..].strip_suffix('/').unwrap_or(&path[1..]))?;
    }
    Ok(Some((target, path)))
}

// Allow a selected parent such as /tmp on macOS to resolve through an
// alias. Never follow the final operand, even if the caller appends '/'.
fn host_path(value: &str, upload: bool, basename: Option<&str>) -> Result<PathBuf> {
    let stripped = value.trim_end_matches('/');
    let trailing = value.ends_with('/');
    let raw = Path::new(if stripped.is_empty() { "/" } else { stripped });
    let last = stripped.rsplit('/').next().unwrap_or_default();
    ensure!(
        last != ".." && (last != "." || stripped == "."),
        "cp requires a named path"
    );
    let path = if matches!(stripped, "." | "") {
        raw.canonicalize()?
    } else {
        validate_relative(last)?;
        let parent = raw
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        parent
            .canonicalize()
            .context("copy parent must exist")?
            .join(last)
    };
    if trailing {
        ensure!(
            path.symlink_metadata()?.is_dir(),
            "trailing / requires an existing directory"
        );
    }
    if upload {
        ensure!(
            path.file_name().is_some(),
            "cannot upload the filesystem root"
        );
        return Ok(path);
    }
    let path = if trailing {
        path.join(basename.context("missing source name")?)
    } else {
        path
    };
    ensure!(
        path.parent().is_some_and(Path::is_dir),
        "destination parent must be a directory"
    );
    match path.symlink_metadata() {
        Ok(m) => ensure!(
            m.is_file(),
            "copy destination must be a regular file or absent; use a trailing / to copy into a directory"
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("inspect destination"),
    }
    Ok(path)
}

fn basename(path: &Path) -> Result<&str> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("cp requires a UTF-8 source basename")?;
    validate_relative(name)?;
    Ok(name)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn guard(host: &Path, protected: &Path) -> Result<()> {
    guard_prefix(host, protected, b"")
}

// When a state directory name contains a variable, protect the literal
// prefix across contexts without rejecting unrelated workspace siblings.
fn guard_prefix(host: &Path, protected: &Path, prefix: &[u8]) -> Result<()> {
    let conflicts = |base: &Path| {
        base.starts_with(host)
            || host.strip_prefix(base).is_ok_and(|suffix| {
                suffix
                    .iter()
                    .next()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(prefix))
            })
    };
    let protected = std::path::absolute(protected)?;
    ensure!(
        !conflicts(&protected),
        "copy path overlaps controller files or state"
    );
    for ancestor in protected.ancestors() {
        match ancestor.canonicalize() {
            Ok(real) => {
                let resolved = real.join(protected.strip_prefix(ancestor)?);
                ensure!(
                    !conflicts(&resolved),
                    "copy path overlaps controller files or state"
                );
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e).context("resolve protected controller path"),
        }
    }
    Ok(())
}

fn guard_controller(path: &Path, cfg: &GatewayConfig, user: &UserContext) -> Result<()> {
    for protected in [
        user.state_dir(),
        user.config_dir(),
        user.home.join(".modal.toml"),
        cfg.source_path.clone(),
    ] {
        guard(path, &protected)?;
    }
    for source in &cfg.source_files {
        guard(path, source)?;
    }
    if let Some(controller) = &cfg.modal {
        guard(path, &controller.config_file)?;
        if let Some(helper) = &controller.helper {
            guard(path, helper)?;
        }
        if let Some(bundle) = super::super::modal::bundle_dir()? {
            guard(path, bundle)?;
        }
        if let Some(ca) = &controller.ca_file {
            guard(path, ca)?;
        }
    }
    #[cfg(feature = "peer")]
    for peer in cfg.targets.peers.values() {
        guard(path, &peer.token_file)?;
        if let Some(ca) = &peer.ca_file {
            guard(path, ca)?;
        }
    }
    Ok(())
}

impl Plan {
    pub(super) fn parse(args: &CopyArgs) -> Result<Self> {
        let (target, guest, local, upload) =
            match (remote(&args.source)?, remote(&args.destination)?) {
                (Some((name, path)), None) => (name, path, &args.destination, false),
                (None, Some((name, path))) => (name, path, &args.source, true),
                _ => bail!("exactly one cp operand must be TARGET:/absolute/path"),
            };
        let filtered = args.gitignore || !args.exclude.is_empty() || !args.exclude_from.is_empty();
        ensure!(
            upload || !args.gitignore,
            "--gitignore is only available on uploads"
        );
        ensure!(
            args.exclude_from.len() <= 32,
            "too many --exclude-from files"
        );
        let rule_files = args
            .exclude_from
            .iter()
            .enumerate()
            .map(|(i, path)| {
                ensure!(
                    remote(path)?.is_none() && !path.ends_with('/'),
                    "--exclude-from requires a local regular file"
                );
                host_path(path, true, None)
                    .with_context(|| format!("resolve --exclude-from file {}", i + 1))
            })
            .collect::<Result<Vec<_>>>()?;
        let source = if upload {
            None
        } else {
            Some(basename(Path::new(guest))?)
        };
        let host = host_path(local, upload, source)?;
        let basename = match source {
            Some(name) => name,
            None => basename(&host)?,
        }
        .to_string();
        Ok(Self {
            target: target.into(),
            guest: guest.into(),
            host,
            basename,
            upload,
            rule_files,
            filtered,
        })
    }

    pub(super) fn command(&self, compress: bool) -> Vec<String> {
        [
            "python3",
            "-I",
            "-B",
            "-S",
            "-c",
            GUEST,
            if self.upload {
                "receive"
            } else if self.filtered {
                "send-filtered"
            } else {
                "send"
            },
            &self.guest,
            &self.basename,
            if compress { "gzip" } else { "none" },
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    pub(super) fn upload_destination(&self) -> Option<PathBuf> {
        self.upload.then(|| {
            if self.guest.ends_with('/') {
                Path::new(&self.guest).join(&self.basename)
            } else {
                PathBuf::from(&self.guest)
            }
        })
    }

    pub(super) fn protect(
        &self,
        cfg: &GatewayConfig,
        context: &RuntimeContext,
        id: Option<&str>,
    ) -> Result<()> {
        let user = UserContext::current()?;
        for path in std::iter::once(&self.host).chain(&self.rule_files) {
            ensure!(
                !path.iter().any(|c| c == ".aw-gateway"),
                "copy path contains private workspace state"
            );
            guard_controller(path, cfg, &user)?;
            // State directories are relative to the workspace. For templated
            // names check the fixed prefix. The selected container also checks
            // its precise runtime paths after identity resolution.
            for (name, target) in cfg.effective_targets()? {
                let Ok(root) =
                    crate::gateway::resolve_target_workspace(&target, &name, &user, id, context)
                else {
                    continue;
                };
                let mut state = root;
                let mut prefix: &[u8] = b"";
                for part in Path::new(&target.workspace.state_dir) {
                    let bytes = part.as_encoded_bytes();
                    if let Some(end) = bytes.iter().position(|b| *b == b'{') {
                        prefix = &bytes[..end];
                        break;
                    }
                    state.push(part);
                }
                guard_prefix(path, &state, prefix)?;
            }
        }
        Ok(())
    }

    pub(super) fn check_container(&self, runtime: &Runtime) -> Result<()> {
        for path in std::iter::once(&self.host).chain(&self.rule_files) {
            if runtime.target.workspace.cleanup != super::WorkspaceCleanup::Never {
                guard(path, &runtime.paths.workspace).context(
                    "keep local copy paths outside workspaces subject to automatic cleanup",
                )?;
            }
            guard(path, &runtime.paths.workspace_state_dir)?;
        }
        let guest = self
            .upload_destination()
            .unwrap_or_else(|| self.guest.clone().into());
        ensure!(
            !overlaps(&guest, &runtime.paths.workspace_state_dir_in_container),
            "copy overlaps guest workspace state"
        );
        if let Ok(relative) = guest.strip_prefix(&runtime.paths.workspace_container_path) {
            let mapped = runtime.paths.workspace.join(relative);
            guard_controller(&mapped, &runtime.cfg, &runtime.identity.user)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templated_state_names_protect_the_workspace_root_and_matching_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let protected = |host: &Path| guard_prefix(host, &root, b".state-").is_err();
        assert!(protected(&root));
        assert!(protected(&root.join(".state-job/control.token")));
        assert!(!protected(&root.join("inputs")));
    }

    #[test]
    fn explicit_names_resolve_without_using_an_image_or_shell() {
        for bad in [
            "t:relative",
            ":/tmp",
            "t:/a/./b",
            "t:/a/..",
            "t:/a//b",
            "t:/a\n",
            "t:/a\\b",
            "t:/.aw-gateway/token",
            "-",
        ] {
            assert!(remote(bad).is_err(), "{bad:?}");
        }
        assert!(remote("./name:/x").unwrap().is_none());
        assert_eq!(
            remote("worker:/src/'$x y/").unwrap(),
            Some(("worker", "/src/'$x y/"))
        );
    }

    #[test]
    fn guest_program_and_maximum_operands_fit_modal_exec() {
        let dir = tempfile::tempdir().unwrap();
        let args = CopyArgs {
            source: format!("builder:/{}", "z".repeat(255)),
            destination: dir.path().join("out").to_str().unwrap().into(),
            session_id: None,
            compress: true,
            exclude: vec!["*".into()],
            exclude_from: vec![],
            gitignore: false,
        };
        let mut plan = Plan::parse(&args).unwrap();
        plan.guest = format!("/{}", "x".repeat(MAX_PATH - 1));
        let command = plan.command(true);
        crate::config::validate_modal_command(&command, Some("/"), &Default::default()).unwrap();
        assert!(serde_json::to_vec(&command).unwrap().len() < 128 * 1024);
    }
}
