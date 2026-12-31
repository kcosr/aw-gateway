//! Structured limits require both a capable engine and independent evidence
//! from the actual container. Neither check is part of lifecycle discovery.

use super::parse::{object, parse_object};
use super::{ContainerInspect, ContainerRuntime, ContainerRuntimeType, read_pipe_to_end};
use crate::config::ContainerLimits;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, value::RawValue};
use std::process::Stdio;
use tokio::time::{Duration, timeout};

#[cfg(test)]
mod tests;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

impl ContainerRuntime {
    pub(crate) fn resource_args(&self, limits: ContainerLimits) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(cpu) = limits.cpu_limit_milli {
            if self.is_podman() {
                args.extend([
                    "--cpu-period".into(),
                    "100000".into(),
                    "--cpu-quota".into(),
                    (u64::from(cpu) * 100).to_string(),
                ]);
            } else {
                // Apple accepts only whole CPUs, checked during selection.
                let cores = format!("{}.{:03}", cpu / 1000, cpu % 1000);
                args.extend([
                    "--cpus".into(),
                    cores.trim_end_matches('0').trim_end_matches('.').to_owned(),
                ]);
            }
        }
        if let Some(mib) = limits.memory_limit_mib {
            args.extend(["--memory".into(), format!("{mib}m")]);
        }
        args
    }

    pub(crate) async fn validate_resource_support(&self, limits: ContainerLimits) -> Result<()> {
        if limits.cpu_limit_milli.is_none() && limits.memory_limit_mib.is_none() {
            return Ok(());
        }
        let mut command = self.async_command().await?;
        let format = match self.kind {
            ContainerRuntimeType::Podman => "json",
            ContainerRuntimeType::Docker | ContainerRuntimeType::Colima => "{{json .}}",
            // The normal platform preflight ran in async_command.
            ContainerRuntimeType::AppleContainer => return Ok(()),
        };
        let engine = self.runtime_label();
        let mut child = command
            .args(["info", "--format", format])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("run {engine} info to check resource support"))?;
        // Keep daemon configuration and diagnostics out of errors. Limit both
        // the time holding the lifecycle lock and the bytes retained.
        let output = timeout(PROBE_TIMEOUT, async {
            let stdout = child.stdout.take().context("missing engine info pipe")?;
            let output = read_pipe_to_end(stdout).await?;
            ensure!(!output.truncated, "{engine} info response too large");
            ensure!(
                child.wait().await?.success(),
                "{engine} info failed while checking resource support"
            );
            Ok::<_, anyhow::Error>(output.bytes)
        })
        .await
        .with_context(|| format!("{engine} info timed out while checking resource support"))??;

        if self.is_podman() {
            check_podman(&output, limits)
        } else {
            check_docker(&output, limits)
        }
    }
}

fn check_podman(output: &[u8], limits: ContainerLimits) -> Result<()> {
    #[derive(Deserialize)]
    struct Info {
        #[serde(deserialize_with = "object")]
        host: Host,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Host {
        cgroup_version: String,
        cgroup_manager: String,
        #[serde(default)]
        cgroup_controllers: Value,
        #[serde(deserialize_with = "object")]
        security: Security,
    }
    #[derive(Deserialize)]
    struct Security {
        rootless: bool,
    }

    let Info { host } =
        parse_object(output).context("podman info did not report valid cgroup capabilities")?;
    ensure!(
        matches!(host.cgroup_manager.as_str(), "systemd" | "cgroupfs"),
        "Podman resource limits require an active cgroup manager"
    );
    if host.cgroup_version == "v1" {
        ensure!(
            !host.security.rootless,
            "rootless Podman on cgroup v1 ignores resource limits. Use a host with cgroup v2"
        );
        return Ok(());
    }
    ensure!(
        host.cgroup_version == "v2",
        "unsupported Podman cgroup version"
    );
    let controllers = host
        .cgroup_controllers
        .as_array()
        .filter(|items| items.iter().all(Value::is_string))
        .context("podman info did not report valid cgroup v2 controllers")?;
    for (limit, name) in [
        (limits.cpu_limit_milli, "cpu"),
        (limits.memory_limit_mib, "memory"),
    ] {
        ensure!(
            limit.is_none() || controllers.iter().any(|item| item == name),
            "Podman resource limits require the {name} cgroup v2 controller"
        );
    }
    Ok(())
}

fn check_docker(output: &[u8], limits: ContainerLimits) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Info {
        cgroup_driver: String,
        #[serde(default)]
        cpu_cfs_period: Value,
        #[serde(default)]
        cpu_cfs_quota: Value,
        #[serde(default)]
        memory_limit: Value,
    }

    let info: Info =
        parse_object(output).context("docker info did not report valid cgroup capabilities")?;
    ensure!(
        matches!(info.cgroup_driver.as_str(), "systemd" | "cgroupfs"),
        "Docker resource limits require an active cgroup driver"
    );
    ensure!(
        limits.cpu_limit_milli.is_none()
            || (info.cpu_cfs_period.as_bool() == Some(true)
                && info.cpu_cfs_quota.as_bool() == Some(true)),
        "Docker CPU limits require CpuCfsPeriod and CpuCfsQuota support"
    );
    ensure!(
        limits.memory_limit_mib.is_none() || info.memory_limit.as_bool() == Some(true),
        "Docker memory limits require MemoryLimit support"
    );
    Ok(())
}

// An absent CPU representation can be supplied by the alternative. A
// malformed representation must never be treated as absent or as zero.
#[derive(Clone, Copy, Debug, Default)]
enum Reading {
    #[default]
    Missing,
    Invalid,
    Number(u64),
}

impl<'de> Deserialize<'de> for Reading {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        Ok(raw.get().parse().map_or(Self::Invalid, Self::Number))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ObservedResources {
    unverified_cgroup: bool,
    cpu: Option<Cpu>,
    memory: Reading,
}

#[derive(Clone, Copy, Debug)]
enum Cpu {
    Linux {
        period: Reading,
        quota: Reading,
        nano: Reading,
    },
    Apple(Reading),
}

impl Cpu {
    fn matches(self, milli: u32) -> bool {
        use Reading::{Missing, Number};
        match self {
            Self::Apple(Number(cores)) => {
                milli.is_multiple_of(1000) && u64::from(milli / 1000) == cores
            }
            Self::Apple(_) => false,
            Self::Linux {
                period,
                quota,
                nano,
            } => {
                let ratio = match (period, quota) {
                    (Missing, Missing) | (Number(0), Number(0)) => None,
                    (Number(p), Number(q)) if p > 0 && q > 0 => Some((p, q)),
                    _ => return false,
                };
                let nanocpus = match nano {
                    Missing | Number(0) => None,
                    Number(n) => Some(n),
                    _ => return false,
                };
                (ratio.is_some() || nanocpus.is_some())
                    && ratio.is_none_or(|(p, q)| {
                        u128::from(q) * 1000 == u128::from(milli) * u128::from(p)
                    })
                    && nanocpus.is_none_or(|n| n == u64::from(milli) * 1_000_000)
            }
        }
    }
}

// Rootless Podman with cgroupfs can report the requested limits even if
// the runtime left the container in its caller's cgroup. Require the full
// container ID in a component of the engine's path, allowing child cgroups.
fn dedicated_cgroup(state: &RawValue, id: &str) -> bool {
    #[derive(Deserialize)]
    struct State {
        #[serde(rename = "CgroupPath")]
        path: String,
    }
    let Some(State { path }) = parse_object(state.get().as_bytes()) else {
        return false;
    };
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let mut found = false;
    for part in relative.split('/') {
        if matches!(part, "" | "." | "..") || part.contains('\0') {
            return false;
        }
        found |= part == id
            || part.strip_prefix("libpod-") == Some(id)
            || part.strip_prefix("libpod-payload-") == Some(id);
    }
    found
}

impl ObservedResources {
    // A separate, selective decode preserves identity, state and labels even
    // when the engine reports malformed or duplicate resource fields.
    pub(super) fn linux(stdout: &[u8], running_podman_id: Option<&str>) -> Self {
        #[derive(Deserialize)]
        struct Row<'a> {
            #[serde(borrow, rename = "State")]
            state: &'a RawValue,
            #[serde(rename = "HostConfig", deserialize_with = "object")]
            host: Host,
        }
        fn default_cgroups() -> String {
            "default".into()
        }
        #[derive(Deserialize, Default)]
        #[serde(default, rename_all = "PascalCase")]
        struct Host {
            cpu_period: Reading,
            cpu_quota: Reading,
            nano_cpus: Reading,
            memory: Reading,
            #[serde(default = "default_cgroups")]
            cgroups: String,
            cgroup_manager: Value,
        }
        let Ok([Row { host, state }]) = serde_json::from_slice::<[Row; 1]>(stdout) else {
            return Self::default();
        };
        // Podman may report disabled cgroups alongside nonzero settings.
        // Docker omits this field.
        if !matches!(
            host.cgroups.as_str(),
            "default" | "enabled" | "split" | "no-conmon"
        ) {
            return Self::default();
        }
        Self {
            unverified_cgroup: running_podman_id.is_some_and(|id| {
                match host.cgroup_manager.as_str() {
                    Some("systemd") => false,
                    Some("cgroupfs") => !dedicated_cgroup(state, id),
                    _ => true,
                }
            }),
            cpu: Some(Cpu::Linux {
                period: host.cpu_period,
                quota: host.cpu_quota,
                nano: host.nano_cpus,
            }),
            memory: host.memory,
        }
    }

    pub(super) fn apple(stdout: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct Row {
            #[serde(deserialize_with = "object")]
            configuration: Configuration,
        }
        #[derive(Deserialize)]
        struct Configuration {
            #[serde(deserialize_with = "object")]
            resources: Resources,
        }
        #[derive(Deserialize, Default)]
        #[serde(default, rename_all = "camelCase")]
        struct Resources {
            cpus: Reading,
            memory_in_bytes: Reading,
        }
        let Ok([Row { configuration }]) = serde_json::from_slice::<[Row; 1]>(stdout) else {
            return Self::default();
        };
        Self {
            unverified_cgroup: false,
            cpu: Some(Cpu::Apple(configuration.resources.cpus)),
            memory: configuration.resources.memory_in_bytes,
        }
    }
}

impl ContainerInspect {
    pub(crate) fn verify_resources(&self, limits: ContainerLimits) -> Result<()> {
        if limits.cpu_limit_milli.is_none() && limits.memory_limit_mib.is_none() {
            return Ok(());
        }
        ensure!(
            !self.observed_resources.unverified_cgroup,
            "cannot verify a dedicated container cgroup. Check the Podman cgroup manager and delegation of the requested controllers"
        );
        if let Some(cpu) = limits.cpu_limit_milli {
            ensure!(
                self.observed_resources
                    .cpu
                    .is_some_and(|observed| observed.matches(cpu)),
                "cannot verify container cpu_limit against its recorded setting"
            );
        }
        if let Some(mib) = limits.memory_limit_mib {
            ensure!(
                matches!(self.observed_resources.memory, Reading::Number(n) if n == u64::from(mib) * 1_048_576),
                "cannot verify container memory_limit_mib against its recorded setting"
            );
        }
        Ok(())
    }
}
