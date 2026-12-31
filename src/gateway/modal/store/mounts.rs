//! Check static declarations before writing provider state. Check actual
//! rendered paths (including dynamic workspace and control paths) again
//! when a mixed profile prepares the mounts for a local container.
use crate::config::GatewayConfig;
use crate::paths::{self, UserContext};
use crate::template::{self, Vars};
use anyhow::{Context, Result, ensure};
use std::path::{Component, Path, PathBuf};

// Some workspace and controller directories will not exist yet. Resolve
// existing aliases but never treat a dangling symlink or EACCES as absence.
fn physical(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for prefix in absolute.ancestors() {
        if super::files::exists(prefix)? {
            let suffix = absolute.strip_prefix(prefix)?;
            ensure!(
                suffix
                    .components()
                    .all(|p| matches!(p, Component::Normal(_))),
                "unresolved parent in guest mount path"
            );
            return Ok(prefix.canonicalize()?.join(suffix));
        }
    }
    anyhow::bail!("cannot resolve guest mount")
}

pub(in crate::gateway) fn check_mount(
    user: &UserContext,
    credential: &Path,
    mount: &Path,
) -> Result<()> {
    let mount = physical(mount)?;
    let state = physical(&user.state_dir().join("modal"))?;
    if let Some(bundle) = super::super::bundle_dir()? {
        let bundle = physical(bundle)?;
        ensure!(
            !bundle.starts_with(&mount) && !mount.starts_with(&bundle),
            "guest mount overlaps the Modal package"
        );
    }
    // The profile is opened only by the helper. Resolve ancestors here,
    // leaving rejection of non-regular credential files to the helper.
    let profile = physical(credential.parent().context("invalid Modal profile path")?)?.join(
        credential
            .file_name()
            .context("invalid Modal profile name")?,
    );
    ensure!(
        !state.starts_with(&mount) && !mount.starts_with(&state) && !profile.starts_with(&mount),
        "guest mount overlaps private Modal state or credentials"
    );
    Ok(())
}

pub(super) fn check_config(
    cfg: &GatewayConfig,
    user: &UserContext,
    credential: &Path,
) -> Result<()> {
    for (name, target) in cfg.effective_targets()? {
        let mut vars = Vars::from([
            ("user".into(), user.user.clone()),
            ("uid".into(), user.uid.to_string()),
            ("gid".into(), user.gid.to_string()),
            ("home".into(), user.home.display().to_string()),
            ("target".into(), name),
            ("image".into(), target.image.clone()),
            ("image_slug".into(), template::image_slug(&target.image)),
            ("state_dir".into(), user.state_dir().display().to_string()),
        ]);
        if let Ok(value) = template::render(&target.workspace.path, &vars) {
            let workspace = paths::resolve_workspace(&user.home, &value);
            check_mount(user, credential, &workspace)?;
            vars.insert("workspace".into(), workspace.display().to_string());
        }
        for mount in &target.container_mounts {
            if let Ok(value) = template::render(&mount.source, &vars) {
                check_mount(user, credential, Path::new(&value))?;
            }
        }
    }
    Ok(())
}
