//! Separate create and attach steps for a guest with one durable owner.
use super::{ContainerRunSpec, ContainerRuntime, RunRejected, apply_command_env};
use anyhow::{Context, ensure};
use std::process::Stdio;

pub(crate) struct WorkspaceMount {
    pub container: String,
    pub uid: Option<u32>,
    pub source: std::path::PathBuf,
}

impl ContainerRuntime {
    /// Ownership is exclusive across Gateway targets and runtime contexts.
    /// Unlike the status listing, this query includes every context in the
    /// selected engine and omits stopped containers.
    pub(crate) async fn potential_workspace_mounts(&self) -> anyhow::Result<Vec<WorkspaceMount>> {
        if self.kind == super::ContainerRuntimeType::Docker {
            return self.docker_workspace_mounts().await;
        }
        ensure!(
            self.is_podman(),
            "owner requires a native Linux container engine"
        );
        let output = self
            .async_command()
            .await?
            .args([
                "ps",
                "--all",
                "--filter",
                "label=io.aw-gateway.gateway=true",
                "--format",
                "json",
            ])
            .output()
            .await
            .context("list Gateway workspace mounts")?;
        ensure!(
            output.status.success(),
            "could not verify active workspace mounts"
        );
        Ok(super::parse::parse_possible_mounts(&output.stdout)?
            .into_iter()
            .filter_map(|mut c| {
                c.labels
                    .remove("io.aw-gateway.workspace.source")
                    .map(|path| WorkspaceMount {
                        container: c.name,
                        uid: None,
                        source: path.into(),
                    })
            })
            .collect())
    }

    /// Create a stopped guest and return its full ID. `RunRejected` means that
    /// Podman finished and refused. Docker CLI errors are ambiguous since
    /// the daemon may keep creating a guest after losing its client.
    pub(crate) async fn create_instance(&self, spec: &ContainerRunSpec) -> anyhow::Result<String> {
        ensure!(
            self.is_podman() || self.kind == super::ContainerRuntimeType::Docker,
            "separate creation requires Podman or Docker"
        );
        let runtime = if self.is_podman() { "podman" } else { "docker" };
        let args = self.run_args(spec);
        ensure!(
            args.first().is_some_and(|arg| arg == "-d"),
            "unexpected {runtime} run arguments"
        );
        let mut command = self.async_command().await?;
        apply_command_env(&mut command, self.run_env(spec));
        let output = command
            .arg("create")
            .args(&args[1..])
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("run {runtime} create"))?;
        if !output.status.success() {
            let message = format!(
                "{runtime} create failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            // A wrapper can report a signal as 128 plus its number.
            if self.is_podman() && matches!(output.status.code(), Some(1..=127)) {
                return Err(RunRejected(message).into());
            }
            anyhow::bail!(message);
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{runtime} create did not return a full container ID"
        );
        Ok(id)
    }

    /// Attach plain pipes. The child leads its own process group because
    /// rootless Podman can leave a helper holding these pipes after a kill.
    #[cfg(feature = "peer")]
    pub(crate) async fn spawn_exec(
        &self,
        spec: &super::ContainerExecSpec,
    ) -> anyhow::Result<tokio::process::Child> {
        let mut command = self.async_command().await?;
        apply_command_env(&mut command, self.exec_env(spec));
        command
            .arg("exec")
            .args(self.exec_args(spec))
            .stdin(if spec.stdin_tty {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        command.spawn().context("start podman exec")
    }
}
