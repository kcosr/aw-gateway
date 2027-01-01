//! Checks specific to a local Docker engine that will host an owner.
use super::{ContainerRuntime, ContainerRuntimeType};
use anyhow::{Context, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

// Docker emits null for empty slices and maps. A missing field is still an error.
fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct Info {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "OSType")]
    os: String,
    #[serde(rename = "SecurityOptions")]
    #[serde(deserialize_with = "nullable")]
    security: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Guest {
    id: String,
    name: String,
    config: Config,
    state: State,
    #[serde(deserialize_with = "nullable")]
    mounts: Vec<Mount>,
    host_config: HostConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    user: String,
    #[serde(deserialize_with = "nullable")]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct State {
    #[serde(rename = "Status")]
    status: String,
}

#[derive(Deserialize)]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(rename = "Source")]
    source: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig {
    init: Option<bool>,
    pid_mode: String,
    userns_mode: String,
    restart_policy: Restart,
}

#[derive(Deserialize)]
struct Restart {
    #[serde(rename = "Name")]
    name: String,
}

impl ContainerRuntime {
    pub(crate) async fn docker_owner_engine(&self) -> anyhow::Result<String> {
        ensure!(self.kind == ContainerRuntimeType::Docker, "expected Docker");
        let bytes = self
            .endpoint_probe(&["info", "--format", "{{json .}}"])
            .await?;
        let info: Info =
            serde_json::from_slice(&bytes).context("read local Docker engine identity")?;
        ensure!(
            !info.id.trim().is_empty() && info.os == "linux",
            "owner requires a local Linux Docker engine"
        );
        ensure!(
            !info
                .security
                .iter()
                .flat_map(|s| s.split(','))
                .any(|opt| matches!(opt, "name=rootless" | "name=userns" | "rootless" | "userns")),
            "Docker owner requires a rootful engine without user namespace remapping"
        );
        Ok(info.id)
    }

    async fn docker_guest(&self, id: &str) -> anyhow::Result<Option<Guest>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected full Docker container ID"
        );
        let output = self.endpoint_output(&["container", "inspect", id]).await?;
        if self.inspect_reports_absence(id, &output) {
            return Ok(None);
        }
        ensure!(output.status.success(), "Docker inspection failed for {id}");
        let [guest]: [Guest; 1] =
            serde_json::from_slice(&output.stdout).context("inspect Docker owner settings")?;
        ensure!(guest.id == id, "Docker instance changed");
        Ok(Some(guest))
    }

    pub(crate) async fn verify_docker_owner(&self, id: &str) -> anyhow::Result<()> {
        let guest = self
            .docker_guest(id)
            .await?
            .context("Docker guest disappeared before start")?;
        let host = guest.host_config;
        ensure!(
            guest.state.status == "created"
                && guest.config.user == "0:0"
                && host.init == Some(false)
                && matches!(host.pid_mode.as_str(), "" | "private")
                && host.userns_mode.is_empty()
                && matches!(host.restart_policy.name.as_str(), "no" | ""),
            "Docker owner requires a stopped guest, root agent as PID 1, private PIDs and no restart or user namespace override"
        );
        Ok(())
    }

    // Docker's ps text labels lose quoting on paths containing commas. Read
    // the engine's structured mount data, including paused and restarting guests.
    pub(super) async fn docker_workspace_mounts(
        &self,
    ) -> anyhow::Result<Vec<super::instance::WorkspaceMount>> {
        let ids = self
            .endpoint_probe(&[
                "ps",
                "--all",
                "--quiet",
                "--no-trunc",
                "--filter",
                "label=io.aw-gateway.gateway=true",
            ])
            .await?;
        let mut mounts = Vec::new();
        for id in std::str::from_utf8(&ids)?.lines().filter(|s| !s.is_empty()) {
            // A container can disappear between list and inspect.
            let Some(guest) = self.docker_guest(id).await? else {
                continue;
            };
            if matches!(guest.state.status.as_str(), "created" | "dead")
                || (guest.state.status == "exited"
                    && matches!(guest.host_config.restart_policy.name.as_str(), "" | "no"))
            {
                continue;
            }
            let mounted = |source| super::instance::WorkspaceMount {
                container: guest.name.clone(),
                uid: guest
                    .config
                    .labels
                    .get("io.aw-gateway.uid")
                    .and_then(|uid| uid.parse().ok()),
                source,
            };
            if let Some(source) = guest.config.labels.get("io.aw-gateway.workspace.source") {
                mounts.push(mounted(PathBuf::from(source)));
            }
            for mount in guest.mounts {
                if mount.kind == "bind" {
                    mounts.push(mounted(
                        mount
                            .source
                            .filter(|p| p.is_absolute())
                            .context("missing Docker bind source")?,
                    ));
                }
            }
        }
        Ok(mounts)
    }
}
