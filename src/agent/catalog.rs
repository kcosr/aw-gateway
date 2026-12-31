//! Publish non-secret service discovery separately from private agent state.
use crate::config::ContainerAgentConfig;
use crate::fileutil::{AtomicWritePolicy, atomic_write_file};
use crate::service_enablement::{CatalogService, DEFAULT_SERVICE_CATALOG, ServiceCatalog};
use anyhow::Context;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(super) fn publish(config: &ContainerAgentConfig) -> anyhow::Result<()> {
    let path = config
        .service_catalog
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_SERVICE_CATALOG));
    let catalog = ServiceCatalog {
        services: config
            .services
            .iter()
            .filter(|service| service.enablement.is_some())
            .map(|service| CatalogService {
                name: service.name.clone(),
                user: service.user.clone(),
            })
            .collect(),
    };
    // Unconditional-only agents do not acquire a new filesystem requirement.
    // If an earlier run published a catalog, replace it to remove stale entries.
    if catalog.services.is_empty()
        && config.service_catalog.is_none()
        && path
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    publish_to(path, &catalog)
        .with_context(|| format!("publish service catalog {}", path.display()))
}

fn publish_to(path: &Path, catalog: &ServiceCatalog) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .context("service catalog must have a parent directory")?;
    prepare_directory(parent)?;
    let metadata = parent.symlink_metadata()?;
    let uid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "service catalog directory must be a real directory"
    );
    anyhow::ensure!(
        metadata.uid() == uid && metadata.permissions().mode() & 0o022 == 0,
        "service catalog directory must be owned by the agent UID and not writable by group or others"
    );
    match path.symlink_metadata() {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink() && metadata.uid() == uid,
                "existing service catalog must be a regular file owned by the agent UID"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let bytes = serde_json::to_vec_pretty(catalog)?;
    atomic_write_file(path, &bytes, AtomicWritePolicy::fixed_no_fsync(0o644))
}

fn prepare_directory(parent: &Path) -> anyhow::Result<()> {
    let uid = unsafe { libc::geteuid() };
    // Each existing ancestor must be controlled by this agent or root before
    // creating descendants. This also prevents path-based atomic publication
    // from being redirected through a directory another user can rename.
    let ancestors: Vec<_> = parent.ancestors().collect();
    for path in ancestors.into_iter().rev() {
        let mut created = false;
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(path)?;
                created = true;
                path.symlink_metadata()?
            }
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "service catalog ancestor {} must be a real directory",
            path.display()
        );
        anyhow::ensure!(
            metadata.uid() == uid || metadata.uid() == 0,
            "service catalog ancestor {} must be owned by the agent UID or root",
            path.display()
        );
        let mode = metadata.permissions().mode();
        let root_sticky = metadata.uid() == 0 && mode & 0o1000 != 0;
        anyhow::ensure!(
            mode & 0o022 == 0 || root_sticky,
            "service catalog ancestor {} must not be writable by other users",
            path.display()
        );
        if created {
            // A restrictive inherited umask must not hide the public catalog.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ContainerAgentFile;
    use std::os::unix::fs::symlink;

    #[test]
    fn catalog_contains_only_toggleable_names_and_users_and_removes_retired_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("services.json");
        let mut config: ContainerAgentFile = toml::from_str(
            r#"schema_version = "1"
[[container_agent.services]]
name = "optional-worker"
user = "worker"
required = false
command = ["private-command"]
[container_agent.services.enablement]
kind = "user_marker"
[container_agent.services.env.PRIVATE]
value = "private-value"
[[container_agent.services]]
name = "always-on"
command = ["private-other-command"]
"#,
        )
        .unwrap();
        config.container_agent.service_catalog = Some(path.clone());
        publish(&config.container_agent).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("private"));
        assert!(!raw.contains("always-on"));
        let catalog: ServiceCatalog = serde_json::from_str(&raw).unwrap();
        assert_eq!(catalog.services.len(), 1);
        assert_eq!(catalog.services[0].name, "optional-worker");
        assert_eq!(catalog.services[0].user, "worker");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
        config.container_agent.services.clear();
        publish(&config.container_agent).unwrap();
        let catalog: ServiceCatalog =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(catalog.services.is_empty());
    }

    #[test]
    fn catalog_refuses_symlinks_and_untrusted_publication_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("services.json");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "unchanged").unwrap();
        symlink(&victim, &path).unwrap();
        let catalog = ServiceCatalog { services: vec![] };
        assert!(publish_to(&path, &catalog).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "unchanged");
        std::fs::remove_file(&path).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(publish_to(&path, &catalog).is_err());
    }

    #[test]
    fn catalog_refuses_symlink_and_writable_ancestors_and_creates_public_directories() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("public/nested");
        let catalog = ServiceCatalog { services: vec![] };
        publish_to(&parent.join("services.json"), &catalog).unwrap();
        assert_eq!(
            parent.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
        let link = dir.path().join("link");
        symlink(dir.path().join("public"), &link).unwrap();
        assert!(publish_to(&link.join("nested/services.json"), &catalog).is_err());
        std::fs::set_permissions(
            dir.path().join("public"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(publish_to(&parent.join("services.json"), &catalog).is_err());
    }
}
