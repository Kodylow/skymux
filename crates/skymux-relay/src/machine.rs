//! How large the machine is that the relay runs on.

/// The memory that this program may use, going by its container or else the whole machine.
#[cfg(target_os = "linux")]
pub(crate) fn memory_of_machine() -> Option<usize> {
    let read = |path| std::fs::read_to_string(path).ok();
    let limits = [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ];
    let limits = limits.into_iter().filter_map(read);
    let limits = limits.filter_map(|text| text.trim().parse().ok());
    limits.chain(total(&read("/proc/meminfo")?)).min()
}

#[cfg(target_os = "linux")]
fn total(meminfo: &str) -> Option<usize> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib: usize = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn memory_of_machine() -> Option<usize> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn the_size_of_the_machine_is_read_from_the_system() {
        let meminfo = "MemTotal:        4030464 kB\nMemFree:          123 kB\n";
        assert_eq!(total(meminfo), Some(4_030_464 * 1024));
        assert_eq!(total("MemFree: 1 kB"), None);
        assert!(memory_of_machine().is_some());
    }
}
