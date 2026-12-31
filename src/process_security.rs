use crate::config::validate_name;
use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub const PRESERVE_CORE_FOR: &str = "--preserve-core-for";

/// A zero inherited ceiling must still be distinguishable from no opt-in.
#[derive(Debug)]
pub struct StartupLimits(Option<libc::rlim_t>);

impl StartupLimits {
    /// Reconcile clap's result with the exact, separate flag checked at startup.
    pub fn validate(self, names: &[String]) -> anyhow::Result<libc::rlim_t> {
        anyhow::ensure!(
            self.0.is_none() == names.is_empty(),
            "{PRESERVE_CORE_FOR} must be the first argument, followed by a separate value"
        );
        for name in names {
            validate_name(PRESERVE_CORE_FOR, name)?;
        }
        anyhow::ensure!(
            names.windows(2).all(|pair| pair[0] < pair[1]),
            "{PRESERVE_CORE_FOR} requires unique service names in ASCII order"
        );
        Ok(self.0.unwrap_or_default())
    }
}

/// Run before parsing, logging or reading configuration. Failure is fatal
/// because both entrypoints may already hold deployment credentials.
pub fn suppress_process_dumps() -> io::Result<StartupLimits> {
    suppress_process_dumps_with(
        set_platform_dumpable_zero,
        || std::env::args_os().nth(1).as_deref() == Some(OsStr::new(PRESERVE_CORE_FOR)),
        inherited_core_limit,
        set_core_limit,
    )
}

fn suppress_process_dumps_with(
    set_dumpable: impl FnOnce() -> io::Result<()>,
    requested: impl FnOnce() -> bool,
    inherited: impl FnOnce() -> io::Result<libc::rlim_t>,
    set_limit: impl FnOnce(&libc::rlimit) -> io::Result<()>,
) -> io::Result<StartupLimits> {
    set_dumpable()?;
    let preserve = requested();
    let hard = (preserve && cfg!(target_os = "linux"))
        .then(inherited)
        .transpose()?;
    set_limit(&core_limit(hard.unwrap_or_default()))?;
    if preserve && hard.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--preserve-core-for requires Linux",
        ));
    }
    Ok(StartupLimits(hard))
}

fn inherited_core_limit() -> io::Result<libc::rlim_t> {
    let mut limit = core_limit(0);
    if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit.rlim_max)
}

fn core_limit(hard: libc::rlim_t) -> libc::rlimit {
    libc::rlimit {
        rlim_cur: 0,
        rlim_max: hard,
    }
}

/// Construct every bootstrap step and managed service through this helper.
/// Install the limit before any subsequent privilege-drop hook, including
/// when the child stays root. Never change a threaded supervisor's limits.
pub(crate) fn child_command(program: &str, hard: libc::rlim_t) -> Command {
    child_command_with_limit(program, core_limit(hard))
}

fn child_command_with_limit(program: &str, limit: libc::rlimit) -> Command {
    let mut command = Command::new(program);
    // SAFETY: the hook only makes a syscall and captures errno on failure.
    unsafe { command.pre_exec(move || set_core_limit(&limit)) };
    command
}

fn set_core_limit(limit: &libc::rlimit) -> io::Result<()> {
    // Bypass libc thread coordination between fork and exec. On 64-bit Linux
    // rlimit has the kernel prlimit64 layout, and pid zero means this process.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_prlimit64,
            libc::c_long::from(0),
            libc::c_long::from(libc::RLIMIT_CORE),
            limit as *const libc::rlimit,
            std::ptr::null_mut::<libc::rlimit>(),
        )
    };
    #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_CORE, limit) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_platform_dumpable_zero() -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_platform_dumpable_zero() -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_disables_dumpability_before_inspecting_args_and_locks_both_limits() {
        let disabled = std::cell::Cell::new(false);
        let limits = suppress_process_dumps_with(
            || {
                disabled.set(true);
                Ok(())
            },
            || {
                assert!(disabled.get());
                false
            },
            || panic!("the default must not read the inherited ceiling"),
            |limit| {
                assert_eq!((limit.rlim_cur, limit.rlim_max), (0, 0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(limits.validate(&[]).unwrap(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opt_in_preserves_only_the_inherited_hard_limit() {
        for hard in [0, 1 << 20, libc::RLIM_INFINITY] {
            let limits = suppress_process_dumps_with(
                || Ok(()),
                || true,
                || Ok(hard),
                |limit| {
                    assert_eq!((limit.rlim_cur, limit.rlim_max), (0, hard));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(limits.validate(&["a".into(), "b".into()]).unwrap(), hard);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn unsupported_opt_in_still_locks_both_limits() {
        let mut locked = false;
        let err = suppress_process_dumps_with(
            || Ok(()),
            || true,
            || panic!("unsupported platforms must not read the inherited ceiling"),
            |limit| {
                assert_eq!((limit.rlim_cur, limit.rlim_max), (0, 0));
                locked = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(locked);
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn hardening_stops_at_the_first_failure() {
        let denied = || io::Error::from_raw_os_error(libc::EPERM);
        let error = suppress_process_dumps_with(
            || Err(denied()),
            || panic!("must not inspect argv"),
            || panic!("must not read limits"),
            |_| panic!("must not set limits"),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));

        #[cfg(target_os = "linux")]
        {
            let error = suppress_process_dumps_with(
                || Ok(()),
                || true,
                || Err(denied()),
                |_| panic!("must not set limits"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        }

        let error = suppress_process_dumps_with(
            || Ok(()),
            || false,
            || panic!("must not read limits"),
            |_| Err(denied()),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[test]
    fn selection_requires_a_matching_leading_flag_and_canonical_names() {
        assert!(StartupLimits(None).validate(&["worker".into()]).is_err());
        for names in [
            vec![],
            vec!["".into()],
            vec!["a".into(), ".bad".into()],
            vec!["a".into(), "a".into()],
            vec!["a".into(), "A".into()],
        ] {
            assert!(StartupLimits(Some(0)).validate(&names).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_child_limit_prevents_exec() {
        // An invalid soft > hard pair fails even for privileged test runners.
        let invalid = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 0,
        };
        let error = child_command_with_limit("/bin/true", invalid)
            .status()
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn supervisor_children_must_use_child_command() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for pattern in [
            "agent.rs",
            "agent/**/*.rs",
            "bootstrap.rs",
            "bootstrap/**/*.rs",
            "bin/aw-container-*.rs",
        ] {
            for path in glob::glob(src.join(pattern).to_str().unwrap()).unwrap() {
                let path = path.unwrap();
                let code = std::fs::read_to_string(&path).unwrap();
                for line in code.lines().filter(|line| line.contains("Command::new(")) {
                    // Only the bootstrap-to-agent exec replaces the supervisor.
                    assert!(
                        path.ends_with("bootstrap.rs")
                            && line.contains("Command::new(&cfg.agent_program)"),
                        "{} must use child_command: {line}",
                        path.display()
                    );
                }
            }
        }
    }
}
