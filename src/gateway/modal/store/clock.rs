//! Elapsed time must be meaningful after the CLI that created a VM has
//! exited. Both supported clocks include suspend time and reset on reboot.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct Stamp {
    pub unix_ms: u64,
    pub boot_ms: u64,
    pub boot_id: String,
}

impl Stamp {
    pub fn now() -> Result<Self> {
        let (boot_ms, boot_id) = boot_clock()?;
        let stamp = Self {
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?,
            boot_ms,
            boot_id,
        };
        stamp.validate()?;
        Ok(stamp)
    }

    pub fn elapsed(&self) -> Option<Duration> {
        self.elapsed_at(&Self::now().ok()?)
    }

    pub(super) fn elapsed_at(&self, now: &Self) -> Option<Duration> {
        let millis = now.boot_ms.checked_sub(self.boot_ms)?;
        // Wall time can veto an inconsistent reading. It never lengthens
        // the lease or moves its deadline after an ordinary clock correction.
        let difference = now.unix_ms.abs_diff(self.unix_ms.checked_add(millis)?);
        if self.boot_id != now.boot_id || difference > 5_000 {
            return None;
        }
        // Round elapsed up since the two observations are stored in ms.
        Some(Duration::from_millis(millis.checked_add(1)?))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            valid_unix_ms(self.unix_ms)
                && self.boot_ms <= self.unix_ms
                && self.boot_id.len() == 36
                && self.boot_id.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                }),
            "invalid Modal clock reading"
        );
        Ok(())
    }
}

pub(super) fn valid_unix_ms(value: u64) -> bool {
    // UTC has to fit the four-digit year in the status representation.
    value > 0 && value < 253_402_300_800_000
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn boot_clock() -> Result<(u64, String)> {
    #[cfg(target_os = "linux")]
    let clock = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_MONOTONIC_RAW;

    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a writable, initialized timespec.
    if unsafe { libc::clock_gettime(clock, &mut ts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let duration = Duration::new(ts.tv_sec.try_into()?, ts.tv_nsec.try_into()?);
    Ok((duration.as_millis().try_into()?, boot_id()?))
}

#[cfg(target_os = "linux")]
fn boot_id() -> Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

#[cfg(target_os = "macos")]
fn boot_id() -> Result<String> {
    let mut uuid = [0u8; 37];
    let mut len = uuid.len();
    // SAFETY: the output buffer has len writable bytes and newp is null.
    if unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            uuid.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(std::ffi::CStr::from_bytes_until_nul(&uuid)?
        .to_str()?
        .to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_clock() -> Result<(u64, String)> {
    anyhow::bail!("Modal requires a suspend-aware clock and boot identity")
}
