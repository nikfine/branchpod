//! Available physical memory, in bytes. No container or per-process accounting.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Threshold(pub(crate) u64);

impl TryFrom<String> for Threshold {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        [("MiB", 1 << 20), ("GiB", 1 << 30)]
            .into_iter()
            .find_map(|(unit, scale)| {
                value
                    .strip_suffix(unit)?
                    .trim_end()
                    .parse::<u64>()
                    .ok()?
                    .checked_mul(scale)
            })
            .map(Threshold)
            .ok_or("min_free_memory must be a whole number of MiB or GiB, e.g. '2 GiB'")
    }
}

impl Serialize for Threshold {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{} MiB", self.0 >> 20))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn available() -> Result<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").context("cannot read /proc/meminfo")?;
    text.lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")?
                .strip_suffix("kB")?
                .trim()
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
        .context("missing or invalid MemAvailable in /proc/meminfo")
}

#[cfg(windows)]
pub(crate) fn available() -> Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status is writable and its length describes the full structure.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error()).context("GlobalMemoryStatusEx failed");
    }
    Ok(status.ullAvailPhys)
}

#[cfg(target_os = "macos")]
pub(crate) fn available() -> Result<u64> {
    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // The kernel may return an older, shorter revision. Only use the prefix through
    // inactive_count and initialize the tail ourselves (all fields are integers).
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    // SAFETY: count is in integer_t units for this flavor; release our host send right afterwards.
    #[allow(deprecated)] // libc recommends mach2 for the two port accessors only.
    let result = unsafe {
        let host = libc::mach_host_self();
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        result
    };
    anyhow::ensure!(
        result == libc::KERN_SUCCESS,
        "host_statistics64 failed ({result})"
    );
    let required =
        std::mem::offset_of!(libc::vm_statistics64, inactive_count) + size_of::<libc::natural_t>();
    anyhow::ensure!(
        count as usize * size_of::<libc::integer_t>() >= required,
        "host_statistics64 returned only {count} words"
    );
    // SAFETY: the required fields were returned, the rest zeroed; sysconf takes no pointers.
    let (stats, page) = unsafe { (stats.assume_init(), libc::sysconf(libc::_SC_PAGESIZE)) };
    let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count);
    u64::try_from(page)
        .ok()
        .and_then(|size| pages.checked_mul(size))
        .context("invalid VM page size or count")
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn available() -> Result<u64> {
    None.context("available memory is unknown on this system")
}
