//! Runtime checks for finishing a recorded Gateway cleanup.
use super::{
    ContainerExecSpec, ContainerRuntime, ContainerRuntimeType, podman_connection_list_has_default,
};
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_DOCKER_HOST: &str = "unix:///var/run/docker.sock";

impl ContainerRuntime {
    // A configured Unix socket (including a Colima profile) must win over a
    // different context or TLS settings inherited from the invoking shell.
    pub(super) fn docker_env_to_clear(&self) -> &'static [&'static str] {
        if self
            .env
            .get("DOCKER_HOST")
            .is_some_and(|host| host.starts_with("unix://"))
        {
            &[
                "DOCKER_CONTEXT",
                "DOCKER_TLS",
                "DOCKER_TLS_VERIFY",
                "DOCKER_CERT_PATH",
            ]
        } else {
            &[]
        }
    }

    // Only the implicit endpoint needs a Docker context lookup. A Unix socket
    // selected through DOCKER_HOST is as explicit as one in the runtime config.
    fn selected_docker_host(
        &self,
        ambient_host: Option<OsString>,
        ambient_context: Option<OsString>,
    ) -> anyhow::Result<Option<String>> {
        let host = if let Some(host) = self.env.get("DOCKER_HOST") {
            host.clone()
        } else {
            anyhow::ensure!(
                self.kind == ContainerRuntimeType::Docker
                    && ambient_context
                        .as_deref()
                        .is_none_or(|value| value.is_empty() || value == "default"),
                "reconcile requires a configured local Docker socket or the default context"
            );
            let Some(host) = ambient_host else {
                return Ok(None);
            };
            host.into_string()
                .map_err(|_| anyhow::anyhow!("DOCKER_HOST is not valid UTF-8"))?
        };
        anyhow::ensure!(
            host.starts_with("unix:///"),
            "reconcile requires a local Docker socket"
        );
        Ok(Some(host))
    }

    fn local_docker_host(&self) -> anyhow::Result<Option<String>> {
        self.selected_docker_host(
            std::env::var_os("DOCKER_HOST"),
            std::env::var_os("DOCKER_CONTEXT"),
        )
    }

    /// Bind the record to the runtime selection inputs without persisting
    /// environment values. The creation label and full ID identify the actual
    /// instance. A missing container never proves that a store is the right one.
    pub(crate) fn recovery_endpoint(&self) -> anyhow::Result<String> {
        let mut digest = Sha256::new();
        digest.update(self.runtime_label());
        digest.update([0]);
        digest.update(&self.program);
        digest.update([0]);
        match self.kind {
            ContainerRuntimeType::Podman => {
                anyhow::ensure!(
                    cfg!(target_os = "linux")
                        && ["CONTAINER_HOST", "CONTAINER_CONNECTION"]
                            .iter()
                            .all(|key| std::env::var_os(key).is_none()
                                && !self.env.contains_key(*key)),
                    "reconcile requires native local Podman"
                );
                for key in [
                    "HOME",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR",
                    "CONTAINERS_CONF",
                    "CONTAINERS_CONF_OVERRIDE",
                    "CONTAINERS_STORAGE_CONF",
                    "STORAGE_DRIVER",
                    "STORAGE_OPTS",
                ] {
                    if let Some(value) = std::env::var_os(key) {
                        digest.update(key);
                        digest.update([0]);
                        digest.update(value.as_encoded_bytes());
                        digest.update([0]);
                    }
                }
            }
            ContainerRuntimeType::Docker | ContainerRuntimeType::Colima => {
                digest.update(
                    self.local_docker_host()?
                        .as_deref()
                        .unwrap_or(DEFAULT_DOCKER_HOST),
                );
            }
            ContainerRuntimeType::AppleContainer => {}
        }
        Ok(format!("{:x}", digest.finalize()))
    }

    pub(crate) async fn validate_recovery_endpoint(&mut self) -> anyhow::Result<()> {
        match self.kind {
            ContainerRuntimeType::Podman => {
                self.recovery_endpoint()?;
                let connections = self
                    .endpoint_probe(&["system", "connection", "list", "--format", "json"])
                    .await?;
                anyhow::ensure!(
                    !podman_connection_list_has_default(&connections)?,
                    "reconcile requires Podman without a default remote connection"
                );
            }
            ContainerRuntimeType::Docker | ContainerRuntimeType::Colima => {
                self.pin_docker_socket(self.local_docker_host()?).await?;
            }
            ContainerRuntimeType::AppleContainer => {}
        }
        Ok(())
    }

    // An external `docker context use` must not redirect later calls in this sweep.
    async fn pin_docker_socket(&mut self, selected: Option<String>) -> anyhow::Result<()> {
        let host = if let Some(host) = selected {
            host
        } else {
            let context = self.endpoint_probe(&["context", "show"]).await?;
            anyhow::ensure!(
                context.trim_ascii() == b"default",
                "reconcile requires the default Docker context or a configured local socket"
            );
            DEFAULT_DOCKER_HOST.into()
        };
        self.env.insert("DOCKER_HOST".into(), host);
        Ok(())
    }

    pub(super) async fn endpoint_output(
        &self,
        args: &[&str],
    ) -> anyhow::Result<std::process::Output> {
        let mut command = self.async_command().await?;
        let output = tokio::time::timeout(
            PROBE_TIMEOUT,
            command.args(args).kill_on_drop(true).output(),
        )
        .await
        .context("reconcile runtime endpoint check timed out")??;
        Ok(output)
    }

    pub(super) async fn endpoint_probe(&self, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let output = self.endpoint_output(args).await?;
        anyhow::ensure!(
            output.status.success(),
            "reconcile runtime endpoint check failed ({})",
            output.status
        );
        Ok(output.stdout)
    }

    pub(crate) async fn stop_instance(&self, id: &str, timeout: Duration) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.kind != ContainerRuntimeType::AppleContainer,
            "Apple container reconciliation is report-only"
        );
        // Podman calls the flag --time and Docker calls it --timeout.
        let seconds = u32::try_from(timeout.as_nanos().div_ceil(1_000_000_000))
            .context("shutdown_timeout exceeds runtime limit")?;
        self.run_status("stop", ["-t", &seconds.to_string(), id])
            .await
    }

    pub(crate) async fn preserve_process(
        &self,
        id: &str,
        user: &str,
        process: &str,
    ) -> anyhow::Result<bool> {
        // A failed runtime exec can itself exit 1. Only the guest can tell us
        // that pgrep ran and returned an unambiguous no-match.
        let spec = ContainerExecSpec {
            stdin_tty: false,
            stdout_tty: false,
            user: user.into(),
            cwd: None,
            env: Default::default(),
            container_name: id.into(),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"result=$(pgrep -x "$1" 2>&1)
case $? in
    0) # Ignore this probe's own shell when preserving sh.
       if test "$result" = "$$"; then echo absent; else echo present; fi ;;
    1) test -z "$result" && echo absent ;;
    *) exit 2 ;;
esac"#
                    .into(),
                "sh".into(),
                process.into(),
            ],
        };
        let output = self
            .exec_capture_with_timeout(&spec, Some(PROBE_TIMEOUT))
            .await?;
        match (output.exit_code, output.stdout.as_slice()) {
            (0, b"present\n") => Ok(true),
            (0, b"absent\n") => Ok(false),
            _ => anyhow::bail!(
                "cannot check preserved process {process:?} (exit {})",
                output.exit_code
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{InstanceState, parse};
    use crate::test_support::write_executable_fixture;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    #[test]
    fn cleanup_requires_a_positive_runtime_state() {
        use InstanceState::*;
        for (state, expected) in [
            (json!({"Running":false,"Status":"created"}), Created),
            (json!({"Running":true,"Status":"running"}), Running),
            (json!({"Running":false,"Status":"exited"}), Exited),
            (json!({"Running":false,"Status":"stopped"}), Exited),
            (json!({"Running":false,"Status":"removing"}), Removing),
            (json!({"Running":true,"Status":"removing"}), Removing),
            (json!({"Running":false,"Status":"initialized"}), Other),
            (json!({"Running":false}), Other),
            (json!({"Running":false,"Status":"paused"}), Other),
            (json!({"Running":true,"Status":"exited"}), Other),
            (
                json!({"Running":true,"Status":"running","Paused":true}),
                Other,
            ),
            (
                json!({"Running":false,"Status":"exited","Restarting":true}),
                Other,
            ),
        ] {
            let row = json!([{"Id":"id","Name":"name","State":state,"Config":{}}]);
            let (_, actual) = parse::parse_container_inspect(
                row.to_string().as_bytes(),
                ContainerRuntimeType::Podman,
            )
            .unwrap();
            assert_eq!(actual, expected, "{state}");
        }
    }

    #[tokio::test]
    async fn ambient_local_socket_skips_context_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        write_executable_fixture(&program, "#!/bin/sh\necho remote\n");
        let mut runtime = ContainerRuntime {
            kind: ContainerRuntimeType::Docker,
            program: program.display().to_string(),
            env: BTreeMap::new(),
        };
        let socket = "unix:///run/user/42/docker.sock";
        let implicit = runtime.selected_docker_host(None, None).unwrap();
        assert!(runtime.pin_docker_socket(implicit).await.is_err());
        assert!(
            runtime
                .selected_docker_host(Some("ssh://remote".into()), None)
                .is_err()
        );
        assert!(
            runtime
                .selected_docker_host(Some(socket.into()), Some("remote".into()))
                .is_err()
        );
        let explicit = runtime
            .selected_docker_host(Some(socket.into()), None)
            .unwrap();
        assert_eq!(
            runtime
                .selected_docker_host(Some(socket.into()), Some("default".into()))
                .unwrap(),
            explicit
        );
        runtime.pin_docker_socket(explicit).await.unwrap();
        assert_eq!(runtime.env["DOCKER_HOST"], socket);
    }

    #[test]
    fn configured_docker_socket_pins_the_runtime_selection() {
        let mut runtime = ContainerRuntime {
            kind: ContainerRuntimeType::Docker,
            program: "docker".into(),
            env: BTreeMap::from([("DOCKER_HOST".into(), "unix:///run/docker.sock".into())]),
        };
        let selection = runtime.recovery_endpoint().unwrap();
        let command = runtime.command_without_preflight();
        let overrides = command.as_std().get_envs().collect::<BTreeMap<_, _>>();
        assert_eq!(overrides[OsStr::new("DOCKER_CONTEXT")], None);
        assert_eq!(overrides[OsStr::new("DOCKER_TLS_VERIFY")], None);
        runtime
            .env
            .insert("DOCKER_HOST".into(), "unix:///other.sock".into());
        assert_ne!(selection, runtime.recovery_endpoint().unwrap());
        runtime
            .env
            .insert("DOCKER_HOST".into(), "ssh://remote".into());
        assert!(runtime.recovery_endpoint().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_preservation_probe_cannot_authorize_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("runtime");
        write_executable_fixture(&program, "#!/bin/sh\nexec /bin/sleep 60\n");
        let runtime = ContainerRuntime {
            kind: ContainerRuntimeType::Docker,
            program: program.display().to_string(),
            env: BTreeMap::new(),
        };
        let err = runtime
            .preserve_process("id", "guest", "editor")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn preservation_requires_an_explicit_guest_result() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("runtime");
        write_executable_fixture(
            &program,
            r#"#!/bin/sh
[ "$1 $2 $3 $4" = "exec --user guest id" ] || exit 125
shift 4
exec "$@"
"#,
        );
        write_executable_fixture(
            &dir.path().join("pgrep"),
            r#"#!/bin/sh
case "$1 $2" in
    "-x found") echo 123 ;;
    "-x missing") exit 1 ;;
    "-x ambiguous") echo warning >&2; exit 1 ;;
    *) exit 127 ;;
esac
"#,
        );
        let runtime = ContainerRuntime {
            kind: ContainerRuntimeType::Docker,
            program: program.display().to_string(),
            env: BTreeMap::from([("PATH".into(), dir.path().display().to_string())]),
        };
        let probe = |process| runtime.preserve_process("id", "guest", process);
        assert!(probe("found").await.unwrap());
        assert!(!probe("missing").await.unwrap());
        assert!(probe("ambiguous").await.is_err());
        assert!(probe("error").await.is_err());
        write_executable_fixture(&program, "#!/bin/sh\nexit 1\n");
        assert!(probe("missing").await.is_err());
    }
}
