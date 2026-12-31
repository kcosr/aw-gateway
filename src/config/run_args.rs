//! Guard operator arguments before and after template rendering. Each
//! policy reserves only its own options. Native inspection is still required.
use super::{CONTAINER_NETWORK_LABEL, CONTAINER_RESOURCE_LABEL, ContainerRuntimeType};
use anyhow::{Context, Result, bail, ensure};

pub fn validate_container_resource_args(kind: ContainerRuntimeType, args: &[String]) -> Result<()> {
    Policy::Resources.validate(kind, args)
}

pub(crate) fn validate_container_network_args(
    kind: ContainerRuntimeType,
    args: &[String],
    enabled: bool,
) -> Result<()> {
    Policy::Network(enabled).validate(kind, args)
}

#[derive(Clone, Copy)]
enum Policy {
    Resources,
    Network(bool),
}

impl Policy {
    fn conflicts(self, flag: &str) -> bool {
        match self {
            Self::Resources => {
                matches!(
                    flag,
                    "--cpus"
                        | "--nano-cpus"
                        | "--memory"
                        | "--kernel-memory"
                        | "--oom-kill-disable"
                        | "--cgroups"
                        | "--cgroup-conf"
                        | "--cgroup-parent"
                ) || flag.starts_with("--cpu-")
                    || flag.starts_with("--cpuset-")
                    || flag.starts_with("--memory-")
            }
            Self::Network(enabled) => {
                matches!(flag, "--network" | "--net" | "--pod" | "--pod-id-file")
                    || (!enabled
                        && matches!(
                            flag,
                            "--publish"
                                | "--publish-all"
                                | "--network-alias"
                                | "--net-alias"
                                | "--ip"
                                | "--ip6"
                                | "--mac-address"
                                | "--link"
                                | "--link-local-ip"
                                | "--dns"
                                | "--dns-domain"
                                | "--dns-option"
                                | "--dns-opt"
                                | "--dns-search"
                        ))
            }
        }
    }

    fn validate(self, kind: ContainerRuntimeType, args: &[String]) -> Result<()> {
        let setting = match self {
            Self::Resources => "structured container resources",
            Self::Network(_) => "network_enabled",
        };
        for (index, arg) in args.iter().enumerate() {
            let next = args.get(index + 1).map(String::as_str);
            if arg.starts_with("--") {
                let (flag, value) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
                if flag == "--label" {
                    self.check_label(value.or(next))?;
                }
                ensure!(
                    !matches!(flag, "--" | "--label-file") && !self.conflicts(flag),
                    "runtime.extra_run_args option conflicts with {setting}"
                );
            } else if let Some(short) = arg.strip_prefix('-') {
                for (i, option) in short.char_indices() {
                    match option {
                        'm' | 'c' if matches!(self, Self::Resources) => {
                            bail!("runtime.extra_run_args -{option} conflicts with {setting}")
                        }
                        'p' | 'P' if matches!(self, Self::Network(false)) => {
                            bail!("runtime.extra_run_args -{option} conflicts with {setting}")
                        }
                        'l' => {
                            let value = &short[i + 1..];
                            self.check_label(if value.is_empty() {
                                next
                            } else {
                                Some(value.strip_prefix('=').unwrap_or(value))
                            })?;
                            break;
                        }
                        // Attached values are opaque, e.g. -ePATH=/x and -v/opt/pip:/x.
                        '=' | 'e' | 'p' | 'u' | 'v' | 'w' | 'c' | 'm' => break,
                        'a' | 'h' if kind != ContainerRuntimeType::AppleContainer => break,
                        'k' if kind == ContainerRuntimeType::AppleContainer => break,
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn check_label(self, value: Option<&str>) -> Result<()> {
        let value = value.context("runtime.extra_run_args label option needs a key")?;
        let key = value.split_once('=').map_or(value, |(key, _)| key).trim();
        let reserved = match self {
            Self::Resources => CONTAINER_RESOURCE_LABEL,
            Self::Network(_) => CONTAINER_NETWORK_LABEL,
        };
        ensure!(
            !key.is_empty() && key != reserved,
            "runtime.extra_run_args label needs a key other than {reserved}"
        );
        Ok(())
    }
}
