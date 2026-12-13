//! Raise the process open-file limit before asset loading starts (#1142).
//!
//! macOS gives a process that launchd starts a soft `RLIMIT_NOFILE` of 256. Streaming opens many
//! assets at once on the IO pool, and at that limit the asset server fails loads with
//! `Too many open files (os error 24)`. The hard limit is much higher, and a process may raise its
//! own soft limit up to it, so the engine does that once at startup. On macOS the target is the
//! kernel's per-process limit, `kern.maxfilesperproc` (184,320 on an M4 Pro with macOS 27).

/// A soft limit every macOS release accepts (`OPEN_MAX` in `<sys/syslimits.h>`). It is used only
/// when the kernel's per-process limit cannot be read.
#[cfg(target_os = "macos")]
const MACOS_FALLBACK_CAP: u64 = 10_240;

/// The kernel's per-process open-file limit (`kern.maxfilesperproc`). The kernel refuses opens
/// above it whatever the soft limit says, so a higher target only misreports the limit.
#[cfg(target_os = "macos")]
fn platform_cap() -> u64 {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a NUL-terminated C string, `value` and `size` are valid and writable for
    // the duration of the call, and `size` holds the byte size of `value`. No new value is written.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    match u64::try_from(value) {
        Ok(limit) if status == 0 && limit > 0 => limit,
        _ => {
            eprintln!(
                "warning: open-file limit: kern.maxfilesperproc is unreadable; \
                 using {MACOS_FALLBACK_CAP}"
            );
            MACOS_FALLBACK_CAP
        }
    }
}

/// Other Unix platforms enforce the hard limit itself.
#[cfg(all(unix, not(target_os = "macos")))]
fn platform_cap() -> u64 {
    u64::MAX
}

/// The soft limit to request: the hard limit, capped for the platform, and never lower than the
/// current soft limit.
#[cfg(unix)]
pub(crate) fn target_soft_limit(current: u64, hard: u64, platform_cap: u64) -> u64 {
    hard.min(platform_cap).max(current)
}

/// The outcome of [`raise_open_file_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenFileLimit {
    /// The soft limit was raised from `from` to `to`.
    Raised { from: u64, to: u64 },
    /// The soft limit was already at its target.
    Unchanged { current: u64 },
}

/// Raise the soft open-file limit toward the hard limit. Returns the change, or the OS error.
#[cfg(unix)]
pub fn raise_open_file_limit() -> std::io::Result<OpenFileLimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit` for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let current = limit.rlim_cur;
    let target = target_soft_limit(current, limit.rlim_max, platform_cap());
    if target <= current {
        return Ok(OpenFileLimit::Unchanged { current });
    }
    let raised = libc::rlimit {
        rlim_cur: target,
        rlim_max: limit.rlim_max,
    };
    // SAFETY: `raised` is a valid `rlimit` that lives for the duration of the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(OpenFileLimit::Raised {
        from: current,
        to: target,
    })
}

/// Windows has no per-process descriptor soft limit to raise.
#[cfg(not(unix))]
pub fn raise_open_file_limit() -> std::io::Result<OpenFileLimit> {
    Ok(OpenFileLimit::Unchanged { current: 0 })
}

/// Raise the limit and report the result on stderr, so a launch log shows it.
pub fn raise_and_report() {
    match raise_open_file_limit() {
        Ok(OpenFileLimit::Raised { from, to }) => {
            eprintln!("open-file limit: raised the soft limit from {from} to {to}");
        }
        Ok(OpenFileLimit::Unchanged { current }) => {
            eprintln!("open-file limit: soft limit stays at {current}");
        }
        Err(error) => {
            eprintln!(
                "warning: open-file limit: could not raise the soft limit ({error}); \
                 asset loads can fail with \"Too many open files\""
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn target_is_the_hard_limit_within_the_platform_cap() {
        // The macOS launchd default (soft 256, hard unlimited) with this Mac's
        // kern.maxfilesperproc of 184,320.
        assert_eq!(target_soft_limit(256, u64::MAX, 184_320), 184_320);
        assert_eq!(target_soft_limit(256, 4_096, 10_240), 4_096);
        assert_eq!(target_soft_limit(256, 1_048_576, u64::MAX), 1_048_576);
    }

    #[test]
    fn target_never_lowers_the_current_soft_limit() {
        assert_eq!(target_soft_limit(20_000, u64::MAX, 10_240), 20_000);
        assert_eq!(target_soft_limit(4_096, 4_096, 10_240), 4_096);
    }

    #[test]
    fn raising_leaves_a_soft_limit_of_at_least_the_old_value() {
        let before = {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `limit` is a valid, writable `rlimit` for the duration of the call.
            let status = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
            assert_eq!(status, 0);
            limit.rlim_cur
        };
        match raise_open_file_limit().expect("raising the soft limit to the hard limit succeeds") {
            OpenFileLimit::Raised { from, to } => {
                assert_eq!(from, before);
                assert!(to > from);
            }
            OpenFileLimit::Unchanged { current } => assert_eq!(current, before),
        }
    }
}
